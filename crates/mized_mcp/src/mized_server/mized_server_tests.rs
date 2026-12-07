use std::{cell::Cell, path::Path, rc::Rc};

use anyhow::Context as _;
use context_server::listener::McpServerTool;
use fs::FakeFs;
use gpui::{TestAppContext, VisualTestContext};
use project::Project;
use serde_json::{Value, json};
use settings::SettingsStore;
use workspace::{MultiWorkspace, pane::CloseActiveItem};
use zed_actions::assistant::FocusAgent;

use super::{
    comment_tools::{
        AddComment, ClearComments, DeleteComment, EditComment, ListComments, ReadComment,
    },
    file_handoff::OpenMultibuffer,
    workspace_switch::{
        ListBranches, ListRepositories, ListWorkspaces, SwitchBranch, SwitchRepository,
        SwitchWorkspace,
    },
};

#[test]
fn address_file_has_one_publisher() -> anyhow::Result<()> {
    let directory = tempfile::tempdir().context("Could not create the test address folder")?;
    let address_file = directory.path().join("address");
    let first = reserve_test_address(&address_file)?.with_context(|| {
        format!(
            "Could not reserve the first address file {}",
            address_file.display()
        )
    })?;
    publish_test_address(&address_file, Path::new("/test/socket"))?;

    let second = reserve_test_address(&address_file)?;

    assert!(second.is_none());
    assert_eq!(
        std::fs::read_to_string(&address_file).with_context(|| format!(
            "Could not read the test address file {}",
            address_file.display()
        ))?,
        "/test/socket"
    );
    drop(first);
    Ok(())
}

#[test]
fn address_file_preserves_a_live_legacy_socket() -> anyhow::Result<()> {
    let directory =
        tempfile::tempdir().context("Could not create the legacy socket test folder")?;
    let socket_path = directory.path().join("legacy.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket_path).with_context(|| {
        format!(
            "Could not bind the legacy test socket {}",
            socket_path.display()
        )
    })?;
    let address_file = directory.path().join("address");
    publish_test_address(&address_file, &socket_path)?;

    let reservation = reserve_test_address(&address_file)?;

    assert!(reservation.is_none());
    drop(listener);
    Ok(())
}

#[test]
fn address_file_can_reuse_a_stale_socket_path() -> anyhow::Result<()> {
    let directory = tempfile::tempdir().context("Could not create the stale socket test folder")?;
    let socket_path = directory.path().join("stale.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket_path).with_context(|| {
        format!(
            "Could not bind the stale test socket {}",
            socket_path.display()
        )
    })?;
    drop(listener);
    let address_file = directory.path().join("address");
    publish_test_address(&address_file, &socket_path)?;

    let reservation = reserve_test_address(&address_file)?;

    assert!(reservation.is_some());
    Ok(())
}

#[test]
fn terminals_get_the_address_variable() {
    let address = Path::new("/tmp/mized-mcp-address-1/address");

    let environment = super::terminal_mcp_environment(address);

    assert_eq!(
        environment,
        vec![
            ("MIZED".to_owned(), "1".to_owned()),
            (
                "MIZED_MCP_ADRESS".to_owned(),
                "/tmp/mized-mcp-address-1/address".to_owned()
            ),
        ]
    );
}

fn reserve_test_address(path: &Path) -> anyhow::Result<Option<super::McpAddressReservation>> {
    super::reserve_address_file(path)
        .with_context(|| format!("Could not reserve test MCP address {}", path.display()))
}

fn publish_test_address(path: &Path, socket_path: &Path) -> anyhow::Result<()> {
    super::publish_mcp_address(path, socket_path).with_context(|| {
        format!(
            "Could not publish test MCP address {} for {}",
            path.display(),
            socket_path.display()
        )
    })
}

fn init_test(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let settings = SettingsStore::test(cx);
        cx.set_global(settings);
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        editor::init(cx);
    });
}

async fn call<T: McpServerTool>(tool: T, input: Value, cx: &mut gpui::AsyncApp) -> Value {
    let input = serde_json::from_value(input).unwrap();
    let response = tool.run(input, cx).await.unwrap();
    serde_json::to_value(response.structured_content).unwrap()
}

#[gpui::test]
async fn test_mcp_edits_comment_text_and_done_state(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project", json!({ "file.txt": "first\nsecond\n" }))
        .await;
    let project = Project::test(fs, [Path::new("/project")], cx).await;
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
    window
        .update(cx, |root, _, cx| root.set_random_database_id(cx))
        .unwrap();
    let mut async_cx = cx.to_async();
    let location = json!({ "path": "/project/file.txt", "line": 1, "store": "review" });
    let mut input = location.clone();
    input["text"] = json!("Original");
    input["end_line"] = json!(2);
    let mut expected = call(AddComment, input, &mut async_cx).await;

    let mut input = location.clone();
    input["text"] = json!("Revised");
    input["done"] = json!(true);
    expected["comment"]["text"] = json!("Revised");
    expected["comment"]["done"] = json!(true);
    assert_eq!(call(EditComment, input, &mut async_cx).await, expected);

    let mut input = location.clone();
    input["text"] = json!("Final text");
    expected["comment"]["text"] = json!("Final text");
    assert_eq!(call(EditComment, input, &mut async_cx).await, expected);

    let mut input = location.clone();
    input["done"] = json!(false);
    expected["comment"]["done"] = json!(false);
    assert_eq!(call(EditComment, input, &mut async_cx).await, expected);
    assert_eq!(
        call(ReadComment, location.clone(), &mut async_cx).await,
        expected
    );

    let mut input = location.clone();
    input["done"] = json!(true);
    expected["comment"]["done"] = json!(true);
    assert_eq!(call(EditComment, input, &mut async_cx).await, expected);

    let mut input = location.clone();
    input["text"] = json!("Follow up");
    let follow_up = call(AddComment, input, &mut async_cx).await;
    assert_eq!(follow_up["comment"]["text"], "Follow up");
    assert_eq!(call(ReadComment, location, &mut async_cx).await, follow_up);
}

#[gpui::test]
async fn test_mcp_lists_open_and_done_comments(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project", json!({ "file.txt": "first\nsecond\n" }))
        .await;
    let project = Project::test(fs, [Path::new("/project")], cx).await;
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
    window
        .update(cx, |root, _, cx| root.set_random_database_id(cx))
        .unwrap();
    let mut async_cx = cx.to_async();
    for (line, text) in [(1, "Open"), (2, "Done")] {
        call(
            AddComment,
            json!({ "path": "/project/file.txt", "line": line, "text": text }),
            &mut async_cx,
        )
        .await;
    }
    call(
        EditComment,
        json!({ "path": "/project/file.txt", "line": 2, "done": true }),
        &mut async_cx,
    )
    .await;

    let all = call(ListComments, json!({}), &mut async_cx).await;
    let mut done_values = all["comments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|result| (result["comment"]["text"].to_string(), result["comment"]["done"].clone()))
        .collect::<Vec<_>>();
    done_values.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        done_values,
        vec![
            ("\"Done\"".to_owned(), json!(true)),
            ("\"Open\"".to_owned(), json!(false)),
        ]
    );
    for (done, text) in [(false, "Open"), (true, "Done")] {
        let listed = call(ListComments, json!({ "done": done }), &mut async_cx).await;
        let comments = listed["comments"].as_array().unwrap();
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0]["comment"]["text"], text);
    }
}

#[gpui::test]
async fn test_mcp_deletes_the_newest_comment_on_a_line(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project", json!({ "file.txt": "first\nsecond\n" }))
        .await;
    let project = Project::test(fs, [Path::new("/project")], cx).await;
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
    window
        .update(cx, |root, _, cx| root.set_random_database_id(cx))
        .unwrap();
    let mut async_cx = cx.to_async();
    let location = json!({ "path": "/project/file.txt", "line": 1, "store": "review" });
    let mut input = location.clone();
    input["text"] = json!("First");
    call(AddComment, input, &mut async_cx).await;
    let mut input = location.clone();
    input["done"] = json!(true);
    let first = call(EditComment, input, &mut async_cx).await;
    let mut input = location.clone();
    input["text"] = json!("Follow up");
    let added = [first, call(AddComment, input, &mut async_cx).await];

    assert_eq!(
        call(DeleteComment, location.clone(), &mut async_cx).await,
        added[1]
    );
    assert_eq!(
        call(ReadComment, location.clone(), &mut async_cx).await,
        added[0]
    );
    assert_eq!(
        call(DeleteComment, location.clone(), &mut async_cx).await,
        added[0]
    );
    assert_eq!(
        call(ReadComment, location.clone(), &mut async_cx).await,
        json!({ "path": "/project/file.txt", "comment": null })
    );
    let missing = DeleteComment
        .run(serde_json::from_value(location).unwrap(), &mut async_cx)
        .await;
    assert!(missing.is_err());
}

#[gpui::test]
async fn test_mcp_clear_comments_respects_file_and_store(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/project",
        json!({ "first.txt": "first", "second.txt": "second" }),
    )
    .await;
    let project = Project::test(fs, [Path::new("/project")], cx).await;
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
    window
        .update(cx, |root, _, cx| root.set_random_database_id(cx))
        .unwrap();
    let mut async_cx = cx.to_async();
    for (store, path) in [
        ("review", "/project/first.txt"),
        ("review", "/project/second.txt"),
        ("default", "/project/first.txt"),
    ] {
        call(
            AddComment,
            json!({ "store": store, "path": path, "line": 1, "text": "Review" }),
            &mut async_cx,
        )
        .await;
    }
    assert_eq!(
        call(
            ClearComments,
            json!({ "store": "review", "path": "/project/first.txt" }),
            &mut async_cx
        )
        .await,
        json!({ "cleared": 1 })
    );
    let remaining = call(ListComments, json!({ "store": "review" }), &mut async_cx).await;
    let comments = remaining["comments"].as_array().unwrap();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0]["path"], "/project/second.txt");
    for cleared in [1, 0] {
        assert_eq!(
            call(ClearComments, json!({ "store": "review" }), &mut async_cx).await,
            json!({ "cleared": cleared })
        );
    }
    assert_eq!(
        call(ListComments, json!({ "store": "review" }), &mut async_cx).await,
        json!({ "comments": [] })
    );
    let default_store = call(ListComments, json!({}), &mut async_cx).await;
    assert_eq!(default_store["comments"][0]["path"], "/project/first.txt");
}

#[gpui::test]
async fn test_mcp_focus_chat_after_moved_tab_closes(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project", json!({ "file.txt": "first\nsecond\n" }))
        .await;
    let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
    let other = Project::test(fs, [], cx).await;
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let mut window_cx = VisualTestContext::from_window(window.into(), cx);
    let workspace = window
        .read_with(&window_cx, |root, _| root.workspace().clone())
        .unwrap();
    let focused_chat = Rc::new(Cell::new(false));
    workspace.update(&mut window_cx, |workspace, _| {
        let focused_chat = focused_chat.clone();
        workspace.register_action(move |_, _: &FocusAgent, _, _| focused_chat.set(true));
    });
    let completed = Rc::new(Cell::new(false));
    let input = json!({
        "title": "Review",
        "excerpts": [{ "path": "/project/file.txt", "start_line": 1, "end_line": 1 }],
        "focus_chat_on_close": true,
    });
    let task = cx.spawn({
        let completed = completed.clone();
        async move |mut cx| {
            let result = call(OpenMultibuffer, input, &mut cx).await;
            completed.set(true);
            result
        }
    });
    window_cx.run_until_parked();
    assert!(!completed.get());
    assert!(!focused_chat.get());
    let pane = workspace.read_with(&window_cx, |workspace, _| workspace.active_pane().clone());
    assert_eq!(pane.read_with(&window_cx, |pane, _| pane.items_len()), 1);
    let destination = window
        .update(&mut window_cx, |root, window, cx| {
            root.add(workspace.clone(), window, cx);
            let destination = root.test_add_workspace(other, window, cx);
            let destination = destination.read(cx).active_pane().clone();
            let item = pane.read(cx).active_item().unwrap().item_id();
            workspace::move_item(&pane, &destination, item, 0, true, window, cx);
            destination
        })
        .unwrap();
    window_cx.run_until_parked();
    assert!(!completed.get());
    assert_eq!(
        destination.read_with(&window_cx, |pane, _| pane.items_len()),
        1
    );
    let close = window
        .update(&mut window_cx, |root, window, cx| {
            let close = destination.update(cx, |pane, cx| {
                pane.close_active_item(&CloseActiveItem::default(), window, cx)
            });
            root.activate(workspace.clone(), None, window, cx);
            close
        })
        .unwrap();
    close.await.unwrap();
    assert_eq!(task.await, json!({ "title": "Review", "excerpt_count": 1 }));
    window_cx.run_until_parked();
    assert!(focused_chat.get());
}

#[gpui::test]
async fn test_mcp_switches_workspace_repository_and_branch(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/",
        json!({
            "first": { ".git": {} },
            "second": { ".git": {} },
            "other": {},
        }),
    )
    .await;
    fs.insert_branches(Path::new("/first/.git"), &["main"]);
    fs.insert_branches(Path::new("/second/.git"), &["main", "feature"]);
    let project = Project::test(fs.clone(), [Path::new("/first"), Path::new("/second")], cx).await;
    let other = Project::test(fs, [Path::new("/other")], cx).await;
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let source_id = window
        .update(cx, |root, window, cx| {
            let source = root.workspace().clone();
            let source_id = source.update(cx, |workspace, _| {
                workspace.set_random_database_id();
                i64::from(workspace.database_id().unwrap())
            });
            root.add(source, window, cx);
            root.test_add_workspace(other, window, cx);
            source_id
        })
        .unwrap();
    let mut async_cx = cx.to_async();
    let listed = call(ListWorkspaces, json!({}), &mut async_cx).await;
    assert!(
        listed["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .any(|workspace| {
                workspace["workspace_id"] == source_id && workspace["active"] == false
            })
    );
    let workspace = call(
        SwitchWorkspace,
        json!({ "workspace_id": source_id }),
        &mut async_cx,
    )
    .await;
    assert_eq!(workspace["active"], true);
    let repositories = call(
        ListRepositories,
        json!({ "workspace_id": source_id }),
        &mut async_cx,
    )
    .await;
    assert_eq!(repositories["repositories"].as_array().unwrap().len(), 2);
    let repository = call(
        SwitchRepository,
        json!({ "workspace_id": source_id, "path": "/second" }),
        &mut async_cx,
    )
    .await;
    assert_eq!(repository["active"], true);
    let branch = call(
        SwitchBranch,
        json!({ "workspace_id": source_id, "branch": "feature" }),
        &mut async_cx,
    )
    .await;
    assert_eq!(branch, json!({ "branch": "feature", "path": "/second" }));
    let branches = call(
        ListBranches,
        json!({ "workspace_id": source_id }),
        &mut async_cx,
    )
    .await;
    assert!(
        branches["branches"]
            .as_array()
            .unwrap()
            .contains(&json!({ "name": "feature", "current": true }))
    );
}
