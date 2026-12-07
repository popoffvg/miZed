> [!IMPORTANT]
> Remove this line to confirm you've reviewed this PR before submitting.

# miZed

A code editor. miZed is a fork of [Zed](https://zed.dev) with my own changes on top: agent terminals that live in [Herdr Desktop](#herdr-desktop-terminals), a menu that starts a terminal agent with one key, and an inline prompt that a language server or a diff view can open under a line.

### [Download miZed](https://github.com/popoffvg/miZed/releases/latest)

This is a personal fork. I keep it because I want a few editor changes now, and most of them do not belong in the product scope of Zed. Zed is the real project. miZed follows its `main` branch and adds my changes on top.

**Platforms:** macOS (Apple Silicon). Build from source for other platforms.

**Stability:** I use it as my daily editor, and that is most of its QA. A sync with upstream can break things. Bug reports are welcome.

## Features

1. [Herdr Desktop terminals](#herdr-desktop-terminals): the Agent Panel and the Threads Sidebar show the terminals of Herdr Desktop
2. [Terminal agent menu](#terminal-agent-menu): start Claude Code, Codex, Pi, OpenCode, Cursor, Amp, Crush, Copilot, or Gemini with one key
3. [Inline input for language servers](#inline-input-for-language-servers): a language server asks for one line of text in a prompt under a line of the editor
4. [Line comments](#line-comments): comment on lines of a file, a diff, or a commit from the keyboard

### Herdr Desktop terminals

With this setting, each terminal thread of the Agent Panel runs in a terminal of Herdr Desktop:

```json
{
  "agent": {
    "threads_sidebar": {
      "herdr_sessions": true
    }
  }
}
```

- Put the `herdr-app` and `hc` commands of Herdr Desktop on your `PATH`.
- The Threads Sidebar shows the Herdr terminals under their projects, and hides the Zed agent threads.
- A new terminal thread opens a tab in the Herdr space of the project folder. If the folder has no space, miZed creates one.
- Close a row to remove it from the sidebar. The Herdr terminal continues to run.
- The terminal title comes from Herdr, and the sidebar reads it every three seconds.
- The Threads Sidebar shows a green circle for Done, an amber warning for Needs Attention, and a muted circle for Idle. A spinner indicates work in progress.
- A Claude triage hook can set `zed.claude_triage=question` with `hc label` when a reply needs an answer.
- Use `zed.claude_triage=wait` when a background tool, agent, or workflow still runs. The sidebar shows a blue clock.
- Clear the triage label when the next prompt starts or when Claude finishes the work.
- Hold Shift and drag to select text when a terminal app uses the mouse.

Herdr terminals are local. A remote project uses the usual Zed terminals.

### Terminal agent menu

When Herdr terminals are on, the **+** menu of the Agent Panel lists the terminal agents:

- **Terminal** starts a plain shell (`cmd-t`).
- Each agent on your `PATH` gets a number key (`1`, `2`, ...). An agent that is not installed shows "not installed".
- **New space** (`cmd-n`), **New worktree…**, and **Open worktree…** are in the same menu.

To start a different command for an entry, set it by the executable name:

```json
{
  "agent": {
    "terminal_agent_commands": {
      "claude": "claudex"
    }
  }
}
```

### Inline input for language servers

When miZed advertises `capabilities.experimental.zedInlineInput`, a language server can send a `zed/inlineInput` request. miZed then opens a one-line prompt under that line of the active editor:

```json
{
  "jsonrpc": "2.0",
  "id": 7,
  "method": "zed/inlineInput",
  "params": {
    "uri": "file:///project/main.rs",
    "line": 4,
    "placeholder": "Comment…",
    "value": ""
  }
}
```

Enter sends the text as a JSON string. Escape cancels, and the result is `null`. The protocol is in [docs/src/extensions/languages.md](docs/src/extensions/languages.md).

### Line comments

Run `line comments: open line comment` in a file, diff, or commit. The command opens the comment on the first selected line in the write store. If that line has no open comment, the command starts a new one. To add a follow-up, right-click a completed comment’s icon and select **Add Follow-up**. miZed saves the follow-up on the same line in the original store.

Press Enter to save. Press Shift+Enter to add a new line. To delete a comment, clear the text. Then press Enter. Run `line comments: list line comments` to search visible stores and jump to a comment. Comments on past commits include the revision because miZed stores their lines against the working tree.

miZed saves the default store in `~/Library/Application Support/Zed/line_comments/<workspace id>.json`. It saves named stores in the folder with the workspace ID. Each store uses absolute file paths. You can add this binding to your keymap.

```json
[
  {
    "context": "Editor",
    "bindings": { "cmd-.": "line_comments::OpenLineComment" }
  }
]
```

Use the editor or MCP tools for concurrent changes to a store. miZed saves comment sequences when it loads an older store. If miZed cannot save those sequences, the store opens read-only. Preserve those sequences and coordinate direct JSON edits with other writers.

Open the **Comments** panel. Use **Show stores** to filter comments in the panel and editor. Use **Write to** to choose a store for new comments. Each workspace opens with **All stores** visible and **Write to** set to `default`. Only you can change **Write to**.

The `line comments: select line comment store` command opens the **Write to** picker. Select a new name to create a store. miZed saves the store with its first comment. Agents can name a store in `add_comment`. miZed adds new stores to the pickers as soon as it discovers their files.

Build the comment reader from the miZed checkout with `cargo build --locked -p line_comments --bin list-line-comments`. Add the checkout's absolute `target/debug` path to your shell's `PATH`.

Run `hc get "$HC_TERMINAL_ID" --json` in a new miZed Herdr terminal. Find the `zed.workspace_id` label. Pass that ID to `list-line-comments <WORKSPACE_ID>`. Add `--store review` to read the named store. The command prints the store as JSON or `null` if it does not exist. If miZed uses a custom data directory, pass the same `--user-data-dir` to the reader.

### miZed MCP

miZed starts its MCP server on Unix and writes the socket path to `$HOME/.mized-mcp-address`. Set `MIZED_MCP_ADDRESS_FILE` to an absolute path to use a different address file. If another instance uses the file, miZed uses a private temporary file. Set a separate address file for each instance to retain its address across restarts.

New local terminals get `MIZED_MCP_ADRESS` with the address file path and `MIZED=1`. The bridge reads the file for each request. The default address file stays the same when miZed restarts. The socket path can change. The bridge uses this terminal value before any explicit address file argument. Each time miZed creates or attaches to a Herdr terminal, it sets the terminal's `zed.mcp_address` label to its address file. In a Herdr terminal, the bridge reads that label with `hc get "$HC_TERMINAL_ID" --json` for each request and uses it before `MIZED_MCP_ADRESS`, so agents talk to the miZed that attached to the terminal last.

Build miZed and the MCP bridge from the checkout. Start miZed as usual.

```sh
cargo build --locked -p zed -p mized_mcp --bin zed --bin mized-mcp
./target/debug/zed "$PWD"
```

Add this entry to your Codex configuration. Replace the command path with an absolute path. Start a new Codex session after you save the configuration.

```toml
[mcp_servers.mized]
command = "/path/to/zed/target/debug/mized-mcp"
env_vars = ["MIZED_MCP_ADRESS"]
tool_timeout_sec = 900
```

Register the same bridge with Claude Code:

```sh
claude mcp add --scope user mized -- /path/to/zed/target/debug/mized-mcp
```

In a new miZed terminal, run `mized-mcp list` to check the connection. Outside miZed, the bridge uses `MIZED_MCP_ADDRESS_FILE` or `$HOME/.mized-mcp-address` by default.

After miZed restarts, the bridge connects again on the next request. If miZed interrupts a comment write, check the comment store before you retry.

- `add_comment`, `read_comment`, and `list_comments` use named stores per workspace. Pass `store` to select a named store. The default is `default`. Each comment has `done`: `false` when open and `true` when done. Pass `done` to `list_comments` to list only open or only done comments.
- `edit_comment` updates an existing comment in the selected store. Pass its absolute `path` and first `line`. If several comments start there, the tool edits the newest one. Pass `text`, `done`, or both. Set `done` to `true` to mark it done or `false` to reopen it.
- `delete_comment` deletes one comment from the selected store and returns it. Pass its absolute `path` and first `line`. If several comments start there, the tool deletes the newest one. It fails if no comment starts there.
- `clear_comments` deletes open and done comments from the selected store and returns the count. Pass an absolute `path` to clear one file. Omit `path` to clear the entire store.
- `open_file` opens an existing local file by absolute path. Set `wait_for_close` to wait for the tab to close.
- `open_multibuffer` opens excerpts from local files in one editor tab. Give each excerpt an absolute path and an inclusive line range. The tool groups excerpts from each file at that file's first position in the request. Set `wait_for_close` to wait for the tab to close.
- `open_draft` opens supplied Markdown in an editor tab. Close the tab to return the edited text to the caller.

Set `focus_chat_on_close` to `true` on any of these three tools. The tool waits for the tab to close and returns its result. If the workspace is still displayed, the tool also focuses its Agent Panel.

#### Switch workspaces and Git targets

- Run `list_workspaces` to get workspace IDs and root paths. Pass a `workspace_id` to `switch_workspace`.
- Run `list_repositories` to get Git worktree paths. Pass a `path` to `switch_repository` to select that repository.
- Run `list_branches` for the selected repository. Pass a `branch` to `switch_branch` to check out an existing local branch. Git can reject a switch that conflicts with local changes.

The workspace-scoped tools use the active local workspace by default. Pass `workspace_id` to target a specific workspace. `switch_workspace` requires the ID.

#### Run MCP tools from a shell task

Use the same `mized-mcp` binary and address file in your tasks. The CLI prints JSON to stdout. It reports errors on stderr and exits with a nonzero status.

```sh
./target/debug/mized-mcp "$HOME/.mized-mcp-address" list
./target/debug/mized-mcp "$HOME/.mized-mcp-address" call list_comments '{"store":"review"}'
jq -n --rawfile text review.md '{title:"Review", text:$text}' |
  ./target/debug/mized-mcp "$HOME/.mized-mcp-address" call open_draft -
```

Use `list` to get the tool names and input schemas. Omit the JSON argument for a tool with no required inputs. Use `-` to pass a JSON object on stdin. The `open_draft` call waits until you close the tab.

#### Use MCP with the macOS release

Download the CLI archive from the same release as the app. Extract `mized-mcp` into a directory on your `PATH`. Open miZed from Applications.

After miZed opens, check the connection.

```sh
mized-mcp "$HOME/.mized-mcp-address" list
```

Use the path to the extracted `mized-mcp` binary in your Codex configuration.

## Install

### Manual download

From [Releases](https://github.com/popoffvg/miZed/releases), download the `.dmg`, open it, and drag the app to `/Applications`.

The build is not signed with an Apple certificate. Before the first start, remove the quarantine flag:

```sh
xattr -dr com.apple.quarantine "/Applications/miZed.app"
```

The app installs as **miZed**, with an orange icon, and runs next to the official Zed. It uses the `dev` release channel, so it does not download updates from zed.dev. It keeps its own workspace database (`0-dev`). It shares settings (`~/.config/zed`) and extensions (`~/Library/Application Support/Zed`) with Zed.

### Build from source

```sh
git clone git@github.com:popoffvg/miZed.git
cd miZed
CARGO_PROFILE_RELEASE_DEBUG=false script/bundle-mac -i    # release build without debug info, installs into /Applications
```

For the build requirements, see [Building Zed for macOS](./docs/src/development/macos.md).

## Licensing

Zed source code is licensed primarily under GPL-3.0-or-later, with Apache-2.0 components where marked. miZed uses the same licenses. Zed is developed by **Zed Industries, Inc.** This fork is not made or supported by Zed Industries.
