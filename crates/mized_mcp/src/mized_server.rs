mod comment_tools;
mod file_handoff;
#[cfg(test)]
mod mized_server_tests;
mod workspace_switch;

use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Write as _},
    os::unix::{ffi::OsStrExt as _, fs::OpenOptionsExt as _},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context as _, Result, ensure};
use context_server::{
    listener::{McpServer, ToolResponse},
    protocol::supports_protocol_version,
    types::{
        Implementation, InitializeResponse, LATEST_PROTOCOL_VERSION, ProtocolVersion, Request,
        ServerCapabilities, ToolResponseContent, ToolsCapabilities, requests::Initialize,
    },
};
use gpui::{App, AppContext as _, Entity, Global, Task, TaskExt as _, WindowHandle};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use workspace::{MultiWorkspace, Workspace};

use crate::mcp_address::default_mcp_address_file;

struct MizedMcpServer {
    _server: McpServer,
}

impl Global for MizedMcpServer {}

struct McpAddressReservation {
    path: PathBuf,
    _owner: McpAddressOwner,
}

impl Global for McpAddressReservation {}

enum McpAddressOwner {
    Persistent { _lock: File },
    Temporary { _directory: tempfile::TempDir },
}

#[derive(Deserialize, JsonSchema)]
struct WorkspaceTarget {
    /// ID of an open miZed workspace. Defaults to the active local workspace.
    workspace_id: Option<i64>,
}

struct McpPing;

impl Request for McpPing {
    type Params = Option<Value>;
    type Response = Value;
    const METHOD: &'static str = "ping";
}

pub(super) fn start_mized_server(cx: &mut App) {
    let address = match reserve_mcp_address() {
        Ok(address) => address,
        Err(error) => {
            log::error!("Could not reserve the miZed MCP address: {error:#}");
            return;
        }
    };
    let address_file = address.path.clone();
    set_terminal_mcp_address(&address_file, cx);
    cx.set_global(address);
    cx.spawn(async move |cx| {
        let mut retry_delay = Duration::from_secs(1);
        loop {
            match start_mcp_server(&address_file, cx).await {
                Ok(server) => {
                    cx.update(|cx| cx.set_global(MizedMcpServer { _server: server }));
                    return anyhow::Ok(());
                }
                Err(error) => log::warn!("Could not start the miZed MCP server: {error:#}"),
            }
            cx.background_executor().timer(retry_delay).await;
            retry_delay = (retry_delay * 2).min(Duration::from_secs(30));
        }
    })
    .detach_and_log_err(cx);
}

async fn start_mcp_server(address_file: &Path, cx: &mut gpui::AsyncApp) -> Result<McpServer> {
    let mut server = McpServer::new(cx)
        .await
        .context("Could not create the miZed MCP server")?;
    server.handle_request::<Initialize>(|request, _| {
        let protocol_version = if supports_protocol_version(&request.protocol_version) {
            request.protocol_version
        } else {
            ProtocolVersion(LATEST_PROTOCOL_VERSION.to_owned())
        };
        Task::ready(Ok(InitializeResponse {
            protocol_version,
            capabilities: ServerCapabilities {
                tools: Some(ToolsCapabilities { list_changed: None }),
                ..Default::default()
            },
            server_info: Implementation {
                name: "miZed".to_owned(),
                title: None,
                version: env!("CARGO_PKG_VERSION").to_owned(),
                description: None,
            },
            meta: None,
        }))
    });
    server.handle_request::<McpPing>(|_, _| Task::ready(Ok(json!({}))));
    server.add_tool(comment_tools::AddComment);
    server.add_tool(comment_tools::EditComment);
    server.add_tool(comment_tools::ReadComment);
    server.add_tool(comment_tools::ListComments);
    server.add_tool(comment_tools::ClearComments);
    server.add_tool(file_handoff::OpenFile);
    server.add_tool(file_handoff::OpenMultibuffer);
    server.add_tool(file_handoff::OpenDraft);
    server.add_tool(workspace_switch::ListWorkspaces);
    server.add_tool(workspace_switch::SwitchWorkspace);
    server.add_tool(workspace_switch::ListRepositories);
    server.add_tool(workspace_switch::SwitchRepository);
    server.add_tool(workspace_switch::ListBranches);
    server.add_tool(workspace_switch::SwitchBranch);

    let socket_path = server.socket_path().to_owned();
    let address_file = address_file.to_owned();
    cx.background_spawn(async move { publish_mcp_address(&address_file, &socket_path) })
        .await?;
    Ok(server)
}

fn set_terminal_mcp_address(address_file: &Path, cx: &mut App) {
    let default_address_file = default_mcp_address_file()
        .inspect_err(|error| log::warn!("{error:#}"))
        .ok();
    let environment = terminal_mcp_environment(address_file, default_address_file.as_deref());
    cx.set_global(terminal::LocalTerminalEnvironment(
        environment.into_iter().collect(),
    ));
}

/// A terminal without `MIZED_MCP_ADRESS` reads the default address file, and a Herdr
/// terminal without an address label belongs to the miZed that holds that file.
fn terminal_mcp_environment(
    address_file: &Path,
    default_address_file: Option<&Path>,
) -> Vec<(String, String)> {
    let mut environment = vec![("MIZED".to_owned(), "1".to_owned())];
    if Some(address_file) != default_address_file {
        environment.push((
            "MIZED_MCP_ADRESS".to_owned(),
            address_file.to_string_lossy().into_owned(),
        ));
    }
    environment
}

fn reserve_mcp_address() -> Result<McpAddressReservation> {
    match mcp_address_file().and_then(|path| reserve_address_file(&path)) {
        Ok(Some(reservation)) => return Ok(reservation),
        Ok(None) => log::warn!("Another miZed instance uses the requested MCP address file"),
        Err(error) => log::warn!("Could not use the requested miZed MCP address: {error:#}"),
    }
    reserve_temporary_mcp_address()
}

fn reserve_temporary_mcp_address() -> Result<McpAddressReservation> {
    let directory = tempfile::Builder::new()
        .prefix("mized-mcp-address-")
        .tempdir()
        .context("Could not create a private miZed MCP address folder")?;
    let path = directory.path().join("address");
    ensure!(
        path.to_str().is_some(),
        "The miZed MCP address path must use UTF-8: {}",
        path.display()
    );
    publish_mcp_address(&path, Path::new(""))?;
    Ok(McpAddressReservation {
        path,
        _owner: McpAddressOwner::Temporary {
            _directory: directory,
        },
    })
}

fn reserve_address_file(path: &Path) -> Result<Option<McpAddressReservation>> {
    let Some(lock) = try_lock_mcp_address(path)? else {
        return Ok(None);
    };
    if address_has_live_socket(path)? {
        return Ok(None);
    }
    publish_mcp_address(path, Path::new(""))?;
    Ok(Some(McpAddressReservation {
        path: path.to_owned(),
        _owner: McpAddressOwner::Persistent { _lock: lock },
    }))
}

fn address_has_live_socket(path: &Path) -> Result<bool> {
    let address = match fs::read(path) {
        Ok(address) => address,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error).with_context(|| {
                format!("Could not read the miZed MCP address {}", path.display())
            });
        }
    };
    if address.is_empty() {
        return Ok(false);
    }
    let socket_path = Path::new(OsStr::from_bytes(&address));
    let address = socket2::SockAddr::unix(socket_path)
        .with_context(|| format!("Invalid miZed MCP socket path {}", socket_path.display()))?;
    let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)
        .with_context(|| {
            format!(
                "Could not create a miZed MCP address probe socket for {}",
                socket_path.display()
            )
        })?;
    let nonblocking = true;
    socket.set_nonblocking(nonblocking).with_context(|| {
        format!(
            "Could not set the miZed MCP address probe to nonblocking for {}",
            socket_path.display()
        )
    })?;
    match socket.connect(&address) {
        Ok(()) => Ok(true),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::NotFound | ErrorKind::ConnectionRefused
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error).with_context(|| {
            format!(
                "Could not check the miZed MCP socket {}",
                socket_path.display()
            )
        }),
    }
}

fn try_lock_mcp_address(path: &Path) -> Result<Option<File>> {
    let mut lock_path = path.as_os_str().to_os_string();
    lock_path.push(".lock");
    let write_access = true;
    let create_missing = true;
    let truncate_existing = false;
    let lock = OpenOptions::new()
        .write(write_access)
        .create(create_missing)
        .truncate(truncate_existing)
        .mode(0o600)
        .open(&lock_path)
        .with_context(|| {
            format!(
                "Could not open the miZed MCP address lock {}",
                Path::new(&lock_path).display()
            )
        })?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(error)) => Err(error).with_context(|| {
            format!(
                "Could not lock the miZed MCP address file {}",
                path.display()
            )
        }),
    }
}

fn mcp_address_file() -> Result<PathBuf> {
    let address_file =
        match std::env::var_os("MIZED_MCP_ADDRESS_FILE").filter(|path| !path.is_empty()) {
            Some(address_file) => PathBuf::from(address_file),
            None => default_mcp_address_file()?,
        };
    ensure!(
        address_file.is_absolute(),
        "Use an absolute miZed MCP address path: {}",
        address_file.display()
    );
    ensure!(
        address_file.to_str().is_some(),
        "The miZed MCP address path must use UTF-8: {}",
        address_file.display()
    );
    Ok(address_file)
}

fn publish_mcp_address(address_file: &Path, socket_path: &Path) -> Result<()> {
    ensure!(
        address_file.is_absolute(),
        "Use an absolute miZed MCP address path"
    );
    let address_folder = address_file
        .parent()
        .context("The miZed MCP address needs a parent folder")?;
    let mut file = tempfile::NamedTempFile::new_in(address_folder)
        .context("Could not create the miZed MCP address file")?;
    file.write_all(socket_path.as_os_str().as_encoded_bytes())?;
    file.persist(address_file)
        .context("Could not publish the miZed MCP address file")?;
    Ok(())
}

fn mized_workspace(
    workspace_id: Option<i64>,
    cx: &App,
) -> Result<(WindowHandle<MultiWorkspace>, Entity<Workspace>)> {
    if workspace_id.is_none()
        && let Some(window) = cx
            .active_window()
            .and_then(|window| window.downcast::<MultiWorkspace>())
        && let Ok(root) = window.read(cx)
        && root.workspace().read(cx).project().read(cx).is_local()
    {
        return Ok((window, root.workspace().clone()));
    }

    let mut candidates = local_workspaces(cx).filter(|(_, workspace)| {
        workspace_id.is_none_or(|id| workspace.read(cx).database_id().map(i64::from) == Some(id))
    });
    let (window, workspace) = candidates
        .next()
        .context("No matching local miZed workspace is open")?;
    ensure!(
        candidates.next().is_none(),
        "Select a miZed workspace with workspace_id"
    );
    Ok((window, workspace.clone()))
}

fn local_workspaces(
    cx: &App,
) -> impl Iterator<Item = (WindowHandle<MultiWorkspace>, &Entity<Workspace>)> {
    cx.windows()
        .into_iter()
        .filter_map(|window| window.downcast::<MultiWorkspace>())
        .filter_map(|window| window.read(cx).ok().map(|root| (window, root)))
        .flat_map(|(window, root)| root.workspaces().map(move |workspace| (window, workspace)))
        .filter(|(_, workspace)| workspace.read(cx).project().read(cx).is_local())
}

fn mcp_response<T: Serialize>(value: T) -> Result<ToolResponse<T>> {
    Ok(ToolResponse {
        content: vec![ToolResponseContent::Text {
            text: serde_json::to_string(&value)?,
        }],
        structured_content: value,
    })
}
