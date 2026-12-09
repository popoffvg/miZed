use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use editor::{
    Editor, MultiBuffer, PathKey,
    actions::{Backspace, NewlineBelow, SelectAll},
    display_map::{Block, BlockId, BlockPlacement, DisplayRow},
    test::editor_content_with_blocks,
};
use fs::{FakeFs, Fs as _};
use git_ui::commit_view::CommitView;
use gpui::{
    Entity, Focusable as _, MouseButton, TestAppContext, VisualContext as _, VisualTestContext,
};
use language::Point;
use project::Project;
use serde_json::json;
use settings::SettingsStore;
use util::path;
use workspace::MultiWorkspace;

use crate::{
    Author, ClearLineCommentStore, CommentStoreName, DeleteLineCommentStore, FoldLineComment,
    LineComment, ListLineComments, OpenLineComment, SelectLineCommentStore, UnfoldLineComment,
    comment_store::{CommentStatus, STORE_VERSION},
    comment_store_path::line_comment_store_path,
};

const FILE: &str = path!("/root/a.rs");
const LOOSE_FILE: &str = path!("/skills/notes/SKILL.md");

fn init_test(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let settings = SettingsStore::test(cx);
        cx.set_global(settings);
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        editor::init(cx);
        crate::init(cx);
    });
}

fn store_text(comments: serde_json::Value) -> String {
    json!({ "version": STORE_VERSION, "files": { FILE: comments } }).to_string()
}

async fn stored_comments(fs: &FakeFs, store_path: &Path) -> serde_json::Value {
    serde_json::from_str(&fs.load(store_path).await.unwrap()).unwrap()
}

/// Opens a file in an editor of a saved workspace on `/root`, and returns the path of its
/// comment store.
pub(super) async fn open_file(
    file: &str,
    store: Option<serde_json::Value>,
    cx: &mut TestAppContext,
) -> (Arc<FakeFs>, Entity<Editor>, PathBuf, VisualTestContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/root"), json!({ "a.rs": "one\ntwo\nthree\nfour\n" }))
        .await;
    fs.insert_tree(
        path!("/skills/notes"),
        json!({ "SKILL.md": "one\ntwo\nthree\nfour\n" }),
    )
    .await;
    let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    let workspace = window
        .read_with(&cx, |multi_workspace, _| {
            multi_workspace.workspace().clone()
        })
        .unwrap();
    let workspace_id = workspace.update(&mut cx, |workspace, _| {
        workspace.set_random_database_id();
        workspace.database_id().unwrap()
    });
    let store_path = line_comment_store_path(workspace_id.into(), &CommentStoreName::default());
    if let Some(store) = store {
        fs.create_dir(store_path.parent().unwrap()).await.unwrap();
        fs.insert_file(&store_path, store_text(store).into_bytes())
            .await;
    }
    let buffer = project
        .update(&mut cx, |project, cx| project.open_local_buffer(file, cx))
        .await
        .unwrap();
    let editor =
        cx.new_window_entity(|window, cx| Editor::for_buffer(buffer, Some(project), window, cx));
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx)
    });
    cx.run_until_parked();
    (fs, editor, store_path, cx)
}

#[gpui::test(iterations = 12)]
async fn test_overlapping_comment_saves_keep_both_comments(cx: &mut TestAppContext) {
    let (fs, editor, store_path, mut cx) = open_file(FILE, None, cx).await;
    let store = editor.read_with(&cx, |editor, cx| {
        crate::editor_comment_store(editor, cx).unwrap()
    });
    let (first, second) = store.update(&mut cx, |store, cx| {
        let add = |store: &mut crate::CommentStore, line, cx: &mut gpui::Context<_>| {
            store.add_comment(
                FILE,
                LineComment {
                    sequence: None,
                    line,
                    end_line: None,
                    text: line.to_string(),
                    done: false,
                    orphaned: false,
                    author: Author::Human,
                },
                cx,
            )
        };
        (add(store, 1, cx), add(store, 2, cx))
    });
    first.await.unwrap();
    second.await.unwrap();
    assert_eq!(
        stored_comments(&fs, &store_path).await["files"][FILE]
            .as_array()
            .unwrap()
            .iter()
            .map(|comment| comment["line"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [1, 2]
    );
    cx.run_until_parked();
    assert_eq!(
        store.read_with(&cx, |store, _| store.comments(FILE).len()),
        2
    );
}

#[gpui::test]
async fn test_done_comment_retries_after_save_failure(cx: &mut TestAppContext) {
    let (fs, editor, store_path, mut cx) =
        open_file(FILE, Some(json!([{ "line": 1, "text": "review" }])), cx).await;
    let store = editor.read_with(&cx, |editor, cx| {
        crate::editor_comment_store(editor, cx).unwrap()
    });
    let original = fs.load(&store_path).await.unwrap();
    fs.pause_events();
    fs.remove_file(&store_path, Default::default())
        .await
        .unwrap();
    fs.create_dir(&store_path).await.unwrap();
    let save = |cx: &mut VisualTestContext| {
        store.update(cx, |store, cx| {
            store.set_comment_status(FILE, 1, None, CommentStatus::Done, cx)
        })
    };
    assert!(save(&mut cx).await.is_err());
    fs.remove_dir(&store_path, Default::default())
        .await
        .unwrap();
    fs.atomic_write(store_path.clone(), original).await.unwrap();
    save(&mut cx).await.unwrap();
    assert_eq!(
        stored_comments(&fs, &store_path).await["files"][FILE][0]["done"],
        true
    );
    fs.unpause_events_and_flush();
}

#[gpui::test]
async fn test_comment_save_preserves_external_changes_before_reload(cx: &mut TestAppContext) {
    let (fs, editor, store_path, mut cx) =
        open_file(FILE, Some(json!([{ "line": 1, "text": "review" }])), cx).await;
    let store = editor.read_with(&cx, |editor, cx| {
        crate::editor_comment_store(editor, cx).unwrap()
    });
    fs.pause_events();
    fs.atomic_write(
        store_path.clone(),
        store_text(json!([
            { "line": 1, "text": "review" },
            { "line": 2, "text": "external" },
        ])),
    )
    .await
    .unwrap();
    store
        .update(&mut cx, |store, cx| {
            store.set_comment_status(FILE, 1, None, CommentStatus::Done, cx)
        })
        .await
        .unwrap();
    let comments = stored_comments(&fs, &store_path).await;
    assert_eq!(comments["files"][FILE][0]["done"], true);
    assert_eq!(comments["files"][FILE][1]["text"], "external");
    fs.atomic_write(
        store_path.clone(),
        store_text(json!([{ "line": 1, "text": "external edit", "done": true }])),
    )
    .await
    .unwrap();
    let (reopen, rename) = store.update(&mut cx, |store, cx| {
        (
            store.edit_comment(FILE, 1, None, Some(false), cx),
            store.edit_comment(FILE, 1, Some("renamed".into()), None, cx),
        )
    });
    let reopened = reopen.await.unwrap();
    assert_eq!(reopened.text, "external edit");
    assert!(!reopened.done);
    let renamed = rename.await.unwrap();
    assert_eq!(renamed.text, "renamed");
    assert!(!renamed.done);
    fs.unpause_events_and_flush();
}

#[gpui::test]
async fn test_comment_spanning_past_excerpt_shows_in_excerpt(cx: &mut TestAppContext) {
    let (_, editor, _, mut cx) = open_file(
        FILE,
        Some(json!([{ "line": 1, "end_line": 4, "text": "review" }])),
        cx,
    )
    .await;
    let workspace = editor.read_with(&cx, |editor, _| editor.workspace().unwrap());
    let project = editor.read_with(&cx, |editor, _| editor.project().unwrap().clone());
    let buffer = project
        .update(&mut cx, |project, cx| project.open_local_buffer(FILE, cx))
        .await
        .unwrap();
    let next_buffer = project
        .update(&mut cx, |project, cx| {
            project.open_local_buffer(LOOSE_FILE, cx)
        })
        .await
        .unwrap();
    let multibuffer = cx.new_window_entity(|_, cx| {
        let mut multibuffer = MultiBuffer::new(project.read(cx).capability());
        multibuffer.set_excerpts_for_path(
            PathKey::sorted(0),
            buffer,
            [Point::new(1, 0)..Point::new(2, 5)],
            0,
            cx,
        );
        multibuffer.set_excerpts_for_path(
            PathKey::sorted(1),
            next_buffer,
            [Point::new(0, 0)..Point::new(0, 3)],
            0,
            cx,
        );
        multibuffer
    });
    let excerpt = cx.new_window_entity(|window, cx| {
        Editor::for_multibuffer(multibuffer, Some(project), window, cx)
    });
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.add_item_to_active_pane(Box::new(excerpt.clone()), None, true, window, cx);
    });
    cx.run_until_parked();
    excerpt.read_with(&cx, |editor, cx| {
        assert_eq!(
            editor
                .highlighted_rows::<crate::LineCommentTargetHighlights>(cx)
                .count(),
            1
        );
    });
    let content = editor_content_with_blocks(&excerpt, &mut cx);
    assert!(content.contains("§ review"), "{content}");
}

#[gpui::test]
async fn test_comments_show_under_their_lines_and_follow_the_store(cx: &mut TestAppContext) {
    let (fs, editor, store_path, mut cx) = open_file(
        FILE,
        Some(json!([
            { "line": 1, "end_line": 2, "text": "check\nthis" },
            { "line": 3, "text": "mine", "author": "agent", "orphaned": true },
        ])),
        cx,
    )
    .await;
    assert_eq!(
        editor_content_with_blocks(&editor, &mut cx),
        "one\ntwo\n§ check\n§ this\nthree\n§ Claude: mine (orphaned)\nfour"
    );

    fs.insert_file(
        &store_path,
        store_text(json!([{ "line": 4, "text": "last" }])).into_bytes(),
    )
    .await;
    cx.run_until_parked();
    assert_eq!(
        editor_content_with_blocks(&editor, &mut cx),
        "one\ntwo\nthree\nfour\n§ last"
    );
}

#[gpui::test]
async fn test_inline_comment_wraps_at_editor_width(cx: &mut TestAppContext) {
    let text = "This comment needs room to wrap. ".repeat(20);
    let (_, editor, _, mut cx) =
        open_file(FILE, Some(json!([{ "line": 1, "text": text }])), cx).await;
    editor.update(&mut cx, |editor, cx| {
        let block_id = editor.addon::<crate::LineCommentAddon>().unwrap().block_ids[0];
        let Some(Block::Custom(block)) = editor
            .display_snapshot(cx)
            .block_for_id(BlockId::Custom(block_id))
        else {
            panic!("The line comment block must exist");
        };
        assert!(block.height.unwrap() > 1);
    });
}

#[gpui::test]
async fn test_inline_comment_copies_text_and_opens_file_reference(cx: &mut TestAppContext) {
    let text = "**Select this**\na.rs:3:2";
    let (_, editor, _, mut cx) =
        open_file(FILE, Some(json!([{ "line": 1, "text": text }])), cx).await;
    let bounds = cx.debug_bounds("line-comment-text").unwrap();
    let start = bounds.origin + gpui::point(gpui::px(1.), bounds.size.height / 4.);
    let end = gpui::point(
        bounds.center().x,
        bounds.origin.y + bounds.size.height * 0.75,
    );
    cx.simulate_mouse_down(start, MouseButton::Left, Default::default());
    cx.simulate_mouse_move(end, MouseButton::Left, Default::default());
    cx.simulate_mouse_up(end, MouseButton::Left, Default::default());
    cx.dispatch_action(markdown::Copy);
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()),
        Some(text.to_string())
    );

    let link = gpui::point(start.x + gpui::px(4.), end.y);
    cx.simulate_click(link, Default::default());
    cx.run_until_parked();
    editor.update(&mut cx, |editor, cx| {
        let snapshot = editor.display_snapshot(cx);
        assert_eq!(
            editor.selections.newest::<Point>(&snapshot).head(),
            Point::new(2, 1)
        );
    });
}

#[gpui::test]
async fn test_gutter_menu_deletes_the_selected_comment(cx: &mut TestAppContext) {
    let (fs, editor, store_path, mut cx) = open_file(
        FILE,
        Some(json!([
            { "line": 1, "sequence": 1, "text": "keep", "done": true },
            { "line": 1, "sequence": 2, "text": "delete" },
        ])),
        cx,
    )
    .await;
    let gutter = editor.read_with(&cx, |editor, _| {
        editor.last_bounds().unwrap().origin + gpui::point(gpui::px(4.), gpui::px(5.))
    });
    cx.simulate_mouse_down(gutter, MouseButton::Right, Default::default());
    cx.simulate_mouse_up(gutter, MouseButton::Right, Default::default());
    cx.run_until_parked();
    let delete = cx.debug_bounds("MENU_ITEM-Delete Line Comment").unwrap();
    cx.simulate_click(delete.center(), Default::default());
    cx.run_until_parked();

    let saved = stored_comments(&fs, &store_path).await;
    let comments = saved["files"][FILE].as_array().unwrap();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0]["text"], "keep");
    assert_eq!(
        editor_content_with_blocks(&editor, &mut cx),
        "one\n§ keep\ntwo\nthree\nfour"
    );
}

#[gpui::test]
async fn test_comment_fold_chevron_and_actions(cx: &mut TestAppContext) {
    let (_, editor, _, mut cx) = open_file(
        FILE,
        Some(json!([{ "line": 1, "end_line": 2, "text": "review\nthese lines" }])),
        cx,
    )
    .await;
    let assert_expanded = |cx: &mut VisualTestContext| {
        assert!(editor_content_with_blocks(&editor, cx).contains("§ review\n§ these lines"));
    };
    let assert_folded = |cx: &mut VisualTestContext| {
        let content = editor_content_with_blocks(&editor, cx);
        assert!(content.contains("one\ntwo\n§"));
        assert!(!content.contains("review"));
        assert!(!content.contains("these lines"));
        assert!(cx.debug_bounds("open-line-comment").is_some());
    };

    assert_expanded(&mut cx);
    let fold = cx.debug_bounds("fold-line-comment").unwrap();
    cx.simulate_click(fold.center(), Default::default());
    cx.run_until_parked();
    assert_folded(&mut cx);

    let unfold = cx.debug_bounds("unfold-line-comment").unwrap();
    cx.simulate_click(unfold.center(), Default::default());
    cx.run_until_parked();
    assert_expanded(&mut cx);

    editor.update_in(&mut cx, |editor, window, cx| {
        window.focus(&editor.focus_handle(cx), cx);
    });
    cx.dispatch_action(FoldLineComment);
    cx.run_until_parked();
    assert_folded(&mut cx);
    cx.dispatch_action(UnfoldLineComment);
    cx.run_until_parked();
    assert_expanded(&mut cx);

    let icon = cx.debug_bounds("open-line-comment").unwrap().center();
    cx.simulate_mouse_down(icon, MouseButton::Right, Default::default());
    cx.simulate_mouse_up(icon, MouseButton::Right, Default::default());
    cx.run_until_parked();
    let fold = cx.debug_bounds("MENU_ITEM-Fold Line Comment").unwrap();
    cx.simulate_click(fold.center(), Default::default());
    cx.run_until_parked();
    assert_folded(&mut cx);
}

#[gpui::test]
async fn test_comment_icon_toggles_and_its_menu_edits(cx: &mut TestAppContext) {
    let (fs, editor, store_path, mut cx) =
        open_file(FILE, Some(json!([{ "line": 3, "text": "rename" }])), cx).await;
    assert!(editor_content_with_blocks(&editor, &mut cx).contains("§ rename"));

    let icon = |cx: &mut VisualTestContext, selector| {
        cx.debug_bounds(selector)
            .expect("The comment icon must remain visible")
            .center()
    };
    let position = icon(&mut cx, "open-line-comment");
    cx.simulate_click(position, Default::default());
    cx.run_until_parked();
    assert_eq!(
        stored_comments(&fs, &store_path).await["files"][FILE][0]["done"],
        true
    );
    assert!(editor_content_with_blocks(&editor, &mut cx).contains("§ rename"));

    let position = icon(&mut cx, "done-line-comment");
    cx.simulate_click(position, Default::default());
    cx.run_until_parked();
    assert_eq!(
        stored_comments(&fs, &store_path).await["files"][FILE][0]["done"],
        false
    );
    assert!(editor_content_with_blocks(&editor, &mut cx).contains("§ rename"));

    let position = icon(&mut cx, "open-line-comment");
    cx.simulate_click(position, Default::default());
    cx.run_until_parked();
    let store = editor.read_with(&cx, |editor, cx| {
        crate::editor_comment_store(editor, cx).unwrap()
    });
    store
        .update(&mut cx, |store, cx| {
            store.add_comment(
                FILE,
                LineComment {
                    line: 3,
                    sequence: None,
                    end_line: None,
                    text: "follow up".into(),
                    done: false,
                    orphaned: false,
                    author: Author::Human,
                },
                cx,
            )
        })
        .await
        .unwrap();
    cx.run_until_parked();
    let position = icon(&mut cx, "done-line-comment");
    cx.simulate_mouse_move(position, None, Default::default());
    cx.simulate_mouse_down(position, MouseButton::Right, Default::default());
    cx.simulate_mouse_up(position, MouseButton::Right, Default::default());
    cx.run_until_parked();
    let edit = cx
        .debug_bounds("MENU_ITEM-Edit Line Comment")
        .expect("The comment menu must contain an edit action");
    cx.simulate_click(edit.center(), Default::default());
    cx.run_until_parked();
    cx.dispatch_action(SelectAll);
    cx.simulate_input("renamed");
    cx.dispatch_action(NewlineBelow);
    cx.run_until_parked();
    let saved = stored_comments(&fs, &store_path).await;
    assert_eq!(saved["files"][FILE][0]["text"], "follow up");
    assert_eq!(saved["files"][FILE][1]["text"], "renamed");
    assert_eq!(saved["files"][FILE][1]["done"], true);

    let position = icon(&mut cx, "done-line-comment");
    cx.simulate_mouse_down(position, MouseButton::Right, Default::default());
    cx.simulate_mouse_up(position, MouseButton::Right, Default::default());
    cx.run_until_parked();
    let delete = cx.debug_bounds("MENU_ITEM-Delete Line Comment").unwrap();
    cx.simulate_click(delete.center(), Default::default());
    cx.run_until_parked();
    let updated = stored_comments(&fs, &store_path).await;
    assert_eq!(updated["files"][FILE], json!([saved["files"][FILE][0]]));
}

#[gpui::test]
async fn test_list_line_comments_searches_and_opens_the_matching_line(cx: &mut TestAppContext) {
    let (_, editor, _, mut cx) = open_file(
        FILE,
        Some(json!([
            { "line": 1, "text": "check imports" },
            { "line": 3, "text": "rename variable" },
        ])),
        cx,
    )
    .await;
    editor.update_in(&mut cx, |editor, window, cx| {
        window.focus(&editor.focus_handle(cx), cx);
    });
    cx.dispatch_action(ListLineComments);
    cx.run_until_parked();
    cx.simulate_input("rename");
    cx.run_until_parked();
    cx.update(|window, cx| {
        let confirm = cx.build_action("menu::Confirm", None).unwrap();
        window.dispatch_action(confirm, cx);
    });
    cx.run_until_parked();
    editor.update(&mut cx, |editor, cx| {
        let selection = editor
            .selections
            .newest_adjusted(&editor.display_snapshot(cx));
        assert_eq!(selection.start, Point::new(2, 0));
        assert_eq!(selection.end, selection.start);
    });
}

#[gpui::test]
async fn test_comment_read_on_a_commit_opens_the_commit_diff(cx: &mut TestAppContext) {
    let commit = "a".repeat(40);
    let (fs, editor, _, mut cx) = open_file(
        FILE,
        Some(json!([
            { "line": 3, "text": format!("rename variable\n\nread on {commit}") },
        ])),
        cx,
    )
    .await;
    fs.create_dir(path!("/root/.git").as_ref()).await.unwrap();
    cx.run_until_parked();
    editor.update_in(&mut cx, |editor, window, cx| {
        window.focus(&editor.focus_handle(cx), cx);
    });

    cx.dispatch_action(ListLineComments);
    cx.run_until_parked();
    cx.update(|window, cx| {
        let confirm = cx.build_action("menu::Confirm", None).unwrap();
        window.dispatch_action(confirm, cx);
    });
    cx.run_until_parked();

    let workspace = editor.read_with(&cx, |editor, _| editor.workspace().unwrap());
    let opened_commit = workspace.read_with(&cx, |workspace, cx| {
        workspace
            .active_item_as::<CommitView>(cx)
            .map(|view| view.read(cx).commit_sha().to_string())
    });
    assert_eq!(opened_commit, Some(commit));
}

#[gpui::test]
async fn test_prompt_writes_changes_and_deletes_a_comment(cx: &mut TestAppContext) {
    let (fs, editor, store_path, mut cx) = open_file(FILE, None, cx).await;
    cx.update(|_, cx| {
        let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
            settings::DEFAULT_KEYMAP_PATH,
            cx,
        )
        .expect("The default keymap must load");
        cx.bind_keys(bindings);
    });
    let select_lines = |range, cx: &mut VisualTestContext| {
        editor.update_in(cx, |editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([range])
            });
            window.focus(&editor.focus_handle(cx), cx);
        });
    };
    let assert_prompt_above_comments = |cx: &mut VisualTestContext| {
        editor.update(cx, |editor, cx| {
            use editor::ToPoint as _;
            let display = editor.display_snapshot(cx);
            let comment_blocks = &editor.addon::<crate::LineCommentAddon>().unwrap().block_ids;
            let prompt = display
                .blocks_in_range(DisplayRow(0)..DisplayRow(u32::MAX))
                .find_map(|(_, block)| match block {
                    Block::Custom(block) => Some(block),
                    _ => None,
                })
                .expect("The comment prompt must be visible");
            assert!(!comment_blocks.contains(&prompt.id));
            let BlockPlacement::Below(anchor) = prompt.placement else {
                panic!("The comment prompt must be below the target");
            };
            assert_eq!(anchor.to_point(display.buffer_snapshot()), Point::new(2, 5));
        });
    };
    let submit = |text: &str, cx: &mut VisualTestContext| {
        cx.run_until_parked();
        cx.dispatch_action(SelectAll);
        cx.dispatch_action(Backspace);
        for (index, line) in text.split('\n').enumerate() {
            if index > 0 {
                cx.simulate_keystrokes("shift-enter");
            }
            cx.simulate_input(line);
        }
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
    };

    select_lines(Point::new(1, 0)..Point::new(3, 0), &mut cx);
    cx.dispatch_action(OpenLineComment);
    assert_prompt_above_comments(&mut cx);
    submit("rename\nwith reason", &mut cx);
    assert_eq!(
        stored_comments(&fs, &store_path).await,
        json!({ "version": STORE_VERSION, "last_sequence": 1, "files": { FILE: [
            { "line": 2, "sequence": 1, "end_line": 3, "text": "rename\nwith reason", "done": false, "orphaned": false, "author": "human" },
        ] } })
    );
    assert_eq!(
        editor_content_with_blocks(&editor, &mut cx),
        "one\ntwo\nthree\n§ rename\n§ with reason\nfour"
    );
    editor.read_with(&cx, |editor, cx| {
        use editor::ToPoint as _;
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        let targets: Vec<_> = editor
            .highlighted_rows::<crate::LineCommentTargetHighlights>(cx)
            .map(|(range, _)| range.start.to_point(&snapshot)..range.end.to_point(&snapshot))
            .collect();
        assert_eq!(targets, [Point::new(1, 0)..Point::new(2, 5)]);
    });

    let store = editor.read_with(&cx, |editor, cx| {
        crate::editor_comment_store(editor, cx).unwrap()
    });
    store
        .update(&mut cx, |store, cx| {
            store.set_comment_status(FILE, 2, None, CommentStatus::Done, cx)
        })
        .await
        .unwrap();
    assert_eq!(
        stored_comments(&fs, &store_path).await["files"][FILE][0]["done"],
        true
    );

    select_lines(Point::new(1, 0)..Point::new(3, 0), &mut cx);
    cx.dispatch_action(OpenLineComment);
    assert_prompt_above_comments(&mut cx);
    cx.run_until_parked();
    cx.simulate_input("follow up");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    let saved = stored_comments(&fs, &store_path).await;
    let comments = saved["files"][FILE].as_array().unwrap();
    assert_eq!(comments.len(), 2);
    assert_eq!(comments[0]["text"], "follow up");
    assert_eq!(comments[1]["text"], "rename\nwith reason");
    assert_eq!(comments[1]["done"], true);
    assert_eq!(
        editor_content_with_blocks(&editor, &mut cx),
        "one\ntwo\nthree\n§ follow up\n§ rename\n§ with reason\nfour"
    );

    select_lines(Point::new(2, 0)..Point::new(2, 0), &mut cx);
    cx.dispatch_action(OpenLineComment);
    submit("keep", &mut cx);
    let saved = stored_comments(&fs, &store_path).await;
    assert_eq!(saved["files"][FILE][0]["text"], "keep");
    cx.dispatch_action(OpenLineComment);
    submit("", &mut cx);
    let saved = stored_comments(&fs, &store_path).await;
    assert_eq!(saved["files"][FILE].as_array().unwrap().len(), 1);
    assert_eq!(saved["files"][FILE][0], comments[1]);

    store
        .update(&mut cx, |store, cx| {
            store.set_comment_status(FILE, 2, None, CommentStatus::Open, cx)
        })
        .await
        .unwrap();
    assert_eq!(
        stored_comments(&fs, &store_path).await["files"][FILE][0]["done"],
        false
    );

    cx.dispatch_action(OpenLineComment);
    submit("", &mut cx);
    assert_eq!(
        stored_comments(&fs, &store_path).await,
        json!({ "version": STORE_VERSION, "last_sequence": 2, "files": {} })
    );
    assert_eq!(
        editor_content_with_blocks(&editor, &mut cx),
        "one\ntwo\nthree\nfour"
    );
    editor.read_with(&cx, |editor, cx| {
        assert_eq!(
            editor
                .highlighted_rows::<crate::LineCommentTargetHighlights>(cx)
                .count(),
            0
        );
    });
}

#[gpui::test]
async fn test_comment_text_edit_keeps_a_done_change(cx: &mut TestAppContext) {
    let (fs, editor, path, mut cx) =
        open_file(FILE, Some(json!([{ "line": 1, "text": "Original" }])), cx).await;
    let store = editor.read_with(&cx, |editor, cx| {
        crate::editor_comment_store(editor, cx).unwrap()
    });
    cx.dispatch_action(OpenLineComment);
    cx.run_until_parked();
    store
        .update(&mut cx, |store, cx| {
            store.edit_comment(FILE, 1, None, Some(true), cx)
        })
        .await
        .unwrap();
    cx.dispatch_action(SelectAll);
    cx.simulate_input("Edited");
    cx.dispatch_action(NewlineBelow);
    cx.run_until_parked();

    let saved = stored_comments(&fs, &path).await;
    assert_eq!(saved["files"][FILE][0]["text"], "Edited");
    assert_eq!(saved["files"][FILE][0]["done"], true);
}

#[gpui::test]
async fn test_comment_store_filter_keeps_the_write_store(cx: &mut TestAppContext) {
    let (fs, editor, default_path, mut cx) = open_file(
        FILE,
        Some(json!([{ "line": 1, "text": "default comment" }])),
        cx,
    )
    .await;
    let options = editor.read_with(&cx, |editor, cx| {
        crate::comment_store_selection(editor.project().unwrap(), cx).unwrap()
    });
    let review: CommentStoreName = "review".parse().unwrap();
    let named_path = default_path.with_extension("").join("store-review.json");
    fs.atomic_write(
        named_path.clone(),
        store_text(
            json!([{ "line": 1, "text": "agent explanation", "done": true, "author": "agent" }]),
        ),
    )
    .await
    .unwrap();
    cx.run_until_parked();
    let content = editor_content_with_blocks(&editor, &mut cx);
    assert!(content.contains("default comment"));
    assert!(content.contains("agent explanation"));
    options.read_with(&cx, |options, _| {
        assert_eq!(options.write_store_name(), &CommentStoreName::default());
    });

    options.update(&mut cx, |options, cx| {
        options.visible_stores = Some([review.clone()].into());
        cx.notify();
    });
    cx.run_until_parked();
    assert!(!editor_content_with_blocks(&editor, &mut cx).contains("default comment"));
    let position = cx.debug_bounds("done-line-comment").unwrap().center();
    cx.simulate_mouse_down(position, MouseButton::Right, Default::default());
    cx.simulate_mouse_up(position, MouseButton::Right, Default::default());
    cx.run_until_parked();
    let follow_up = cx.debug_bounds("MENU_ITEM-Add Follow-up").unwrap().center();
    cx.simulate_click(follow_up, Default::default());
    cx.run_until_parked();
    cx.simulate_input("follow-up question");
    cx.dispatch_action(NewlineBelow);
    cx.run_until_parked();
    let saved = stored_comments(&fs, &named_path).await;
    assert_eq!(saved["files"][FILE][0]["text"], "follow-up question");
    assert_eq!(saved["files"][FILE][0]["author"], "human");
    assert_eq!(saved["files"][FILE][1]["text"], "agent explanation");
    assert_eq!(saved["files"][FILE][1]["done"], true);

    editor.update_in(&mut cx, |editor, window, cx| {
        editor.change_selections(Default::default(), window, cx, |selections| {
            selections.select_ranges([Point::new(2, 0)..Point::new(2, 0)]);
        });
        window.focus(&editor.focus_handle(cx), cx);
    });
    cx.dispatch_action(OpenLineComment);
    cx.run_until_parked();
    cx.simulate_input("default question");
    cx.dispatch_action(NewlineBelow);
    cx.run_until_parked();
    assert_eq!(
        stored_comments(&fs, &default_path).await["files"][FILE][1]["text"],
        "default question"
    );
    assert_eq!(saved, stored_comments(&fs, &named_path).await);

    cx.dispatch_action(SelectLineCommentStore);
    cx.run_until_parked();
    cx.simulate_input("review");
    cx.run_until_parked();
    cx.update(|window, cx| {
        let confirm = cx.build_action("menu::Confirm", None).unwrap();
        window.dispatch_action(confirm, cx);
    });
    cx.run_until_parked();
    cx.dispatch_action(OpenLineComment);
    cx.run_until_parked();
    cx.simulate_input("review question");
    cx.dispatch_action(NewlineBelow);
    cx.run_until_parked();
    assert_eq!(
        stored_comments(&fs, &named_path).await["files"][FILE][2]["text"],
        "review question"
    );
    let content = editor_content_with_blocks(&editor, &mut cx);
    assert!(content.contains("review question"));
    assert!(!content.contains("default question"));
}

#[gpui::test]
async fn test_file_outside_the_workspace_folders_uses_the_workspace_store(cx: &mut TestAppContext) {
    let (fs, editor, store_path, mut cx) = open_file(LOOSE_FILE, None, cx).await;
    editor.update_in(&mut cx, |editor, window, cx| {
        editor.change_selections(Default::default(), window, cx, |selections| {
            selections.select_ranges([Point::new(0, 0)..Point::new(0, 0)])
        });
        window.focus(&editor.focus_handle(cx), cx);
    });
    cx.dispatch_action(OpenLineComment);
    cx.run_until_parked();
    cx.simulate_input("tighten");
    cx.dispatch_action(NewlineBelow);
    cx.run_until_parked();
    assert_eq!(
        stored_comments(&fs, &store_path).await,
        json!({ "version": STORE_VERSION, "last_sequence": 1, "files": { LOOSE_FILE: [
            { "line": 1, "sequence": 1, "text": "tighten", "done": false, "orphaned": false, "author": "human" },
        ] } })
    );
    assert_eq!(
        editor_content_with_blocks(&editor, &mut cx),
        "one\n§ tighten\ntwo\nthree\nfour"
    );
}

#[gpui::test]
async fn test_confirmed_clear_removes_every_comment_of_the_store(cx: &mut TestAppContext) {
    let (fs, _editor, store_path, mut cx) =
        open_file(FILE, Some(json!([{ "line": 1, "text": "review" }])), cx).await;

    cx.dispatch_action(ClearLineCommentStore);
    cx.run_until_parked();
    cx.simulate_prompt_answer("Clear");
    cx.run_until_parked();

    assert_eq!(stored_comments(&fs, &store_path).await["files"], json!({}));
}

#[gpui::test]
async fn test_cancelled_clear_keeps_the_comments(cx: &mut TestAppContext) {
    let (fs, _editor, store_path, mut cx) =
        open_file(FILE, Some(json!([{ "line": 1, "text": "review" }])), cx).await;
    let original = stored_comments(&fs, &store_path).await;

    cx.dispatch_action(ClearLineCommentStore);
    cx.run_until_parked();
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();

    assert_eq!(stored_comments(&fs, &store_path).await, original);
}

/// Opens `FILE` with a saved `review` store, selects that store for new comments, and returns
/// the path of the `review` store.
async fn open_file_with_review_store(
    cx: &mut TestAppContext,
) -> (
    Arc<FakeFs>,
    Entity<crate::WorkspaceCommentOptions>,
    PathBuf,
    VisualTestContext,
) {
    let (fs, editor, default_path, mut cx) = open_file(FILE, None, cx).await;
    let review_path = default_path.with_extension("").join("store-review.json");
    fs.atomic_write(
        review_path.clone(),
        store_text(json!([{ "line": 1, "text": "review" }])),
    )
    .await
    .unwrap();
    cx.run_until_parked();
    let options = editor.read_with(&cx, |editor, cx| {
        crate::comment_store_selection(editor.project().unwrap(), cx).unwrap()
    });
    options.update(&mut cx, |options, cx| {
        options.set_write_store("review".parse().unwrap(), cx)
    });
    cx.run_until_parked();
    (fs, options, review_path, cx)
}

#[gpui::test]
async fn test_confirmed_delete_removes_the_store_and_selects_the_default(cx: &mut TestAppContext) {
    let (fs, options, review_path, mut cx) = open_file_with_review_store(cx).await;

    cx.dispatch_action(DeleteLineCommentStore);
    cx.run_until_parked();
    cx.simulate_prompt_answer("Delete");
    cx.run_until_parked();

    assert!(!fs.is_file(&review_path).await);
    options.read_with(&cx, |options, _| {
        assert_eq!(options.write_store_name(), &CommentStoreName::default());
        let review = "review".parse().unwrap();
        assert!(options.comment_store(&review).is_none());
    });
}

#[gpui::test]
async fn test_cancelled_delete_keeps_the_store(cx: &mut TestAppContext) {
    let (fs, options, review_path, mut cx) = open_file_with_review_store(cx).await;
    let original = stored_comments(&fs, &review_path).await;

    cx.dispatch_action(DeleteLineCommentStore);
    cx.run_until_parked();
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();

    assert_eq!(stored_comments(&fs, &review_path).await, original);
    options.read_with(&cx, |options, _| {
        assert_eq!(options.write_store_name().to_string(), "review");
    });
}

#[gpui::test]
async fn test_delete_refuses_the_default_store(cx: &mut TestAppContext) {
    let (fs, _editor, store_path, mut cx) =
        open_file(FILE, Some(json!([{ "line": 1, "text": "review" }])), cx).await;
    let original = stored_comments(&fs, &store_path).await;

    cx.dispatch_action(DeleteLineCommentStore);
    cx.run_until_parked();

    assert!(!cx.has_pending_prompt());
    assert_eq!(stored_comments(&fs, &store_path).await, original);
}
