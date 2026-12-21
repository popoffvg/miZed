mod comment_store;
mod comment_store_path;
mod comment_store_picker;
mod line_comment_panel;
mod line_comment_picker;
mod line_comment_text;
#[cfg(test)]
mod line_comments_tests;
mod workspace_comment_stores;

use std::{
    ops::Range,
    path::PathBuf,
    sync::{Arc, OnceLock},
};

use anyhow::{Context as _, Result};
use collections::{HashMap, HashSet};
use comment_store::CommentStatus;
use editor::{
    Anchor, Editor, RowHighlightOptions, SplittableEditor, ToPoint as _,
    display_map::{BlockContext, BlockPlacement, BlockProperties, BlockStyle, CustomBlockId},
};
use git_ui::{commit_view::CommitView, solo_diff_view::SoloDiffView};
use gpui::{
    AnyElement, App, Context, Entity, EntityId, Global, Subscription, Task, WeakEntity, Window,
    actions,
};
use language::{DiskState, LocalFile as _, Point, ToPoint as _};
use line_comment_text::{new_comment_text, render_comment_text};
use ui::{ContextMenu, Disclosure, prelude::*, right_click_menu};
use workspace::{
    Workspace,
    notifications::{NotifyResultExt as _, NotifyTaskExt as _},
};
use workspace_comment_stores::WorkspaceCommentOptions;

pub use comment_store::{Author, CommentStore, LineComment};
pub use comment_store_path::CommentStoreName;
pub use line_comment_panel::add_line_comments_panel;

actions!(
    line_comments,
    [
        /// Edits the open comment on the first selected line or starts a new comment.
        #[action(deprecated_aliases = [
            "line_comments::AddLineComment",
            "line_comments::EditLineComment",
            "git::EditLineComment",
        ])]
        OpenLineComment,
        FoldLineComment,
        UnfoldLineComment,
        /// Searches comments in visible stores.
        ListLineComments,
        /// Selects the store for new line comments.
        SelectLineCommentStore,
        /// Asks for confirmation, then removes every comment from the store for new line comments.
        ClearLineCommentStore,
        /// Asks for confirmation, then deletes the store for new line comments and selects the default store.
        DeleteLineCommentStore,
    ]
);

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, cx| {
        workspace.register_action(|workspace, _: &OpenLineComment, window, cx| {
            prompt_diff_comment(workspace, window, cx)
        });
        workspace.register_action(line_comment_picker::list_line_comments);
        workspace.register_action(comment_store_picker::select_line_comment_store);
        workspace.register_action(clear_line_comment_store);
        workspace.register_action(delete_line_comment_store);
        workspace.register_action(line_comment_panel::toggle_line_comments_panel);
        let project_id = workspace.project().entity_id();
        let workspace_id = cx.entity_id();
        let workspace = cx.weak_entity();
        let selection = cx.new(|_| WorkspaceCommentOptions::default());
        cx.default_global::<ProjectWorkspaces>().0.insert(
            project_id,
            WorkspaceCommentStores {
                workspace,
                selection,
            },
        );
        cx.on_release(move |_, cx| {
            let projects = &mut cx.default_global::<ProjectWorkspaces>().0;
            if projects
                .get(&project_id)
                .is_some_and(|stores| stores.workspace.entity_id() == workspace_id)
            {
                projects.remove(&project_id);
            }
        })
        .detach();
    })
    .detach();
    cx.observe_new(|editor: &mut Editor, _, cx| register_editor(editor, cx))
        .detach();
}

/// The workspace of each project. An editor knows its project when it is created, and its
/// workspace only later.
#[derive(Default)]
struct ProjectWorkspaces(HashMap<EntityId, WorkspaceCommentStores>);

impl Global for ProjectWorkspaces {}

struct WorkspaceCommentStores {
    workspace: WeakEntity<Workspace>,
    selection: Entity<WorkspaceCommentOptions>,
}

/// The lines a comment covers, and the revision of the file the lines were read on.
#[derive(Clone)]
struct CommentTarget {
    abs_path: PathBuf,
    first_line: u32,
    sequence: Option<u64>,
    last_line: u32,
    revision: Option<String>,
}

#[derive(Clone, Copy)]
enum CommentPrompt {
    Open,
    FollowUp,
}

#[derive(Clone, Copy)]
enum CommentFold {
    Folded,
    Unfolded,
}

/// The 1-based first and last line that a selection covers. A selection that ends at the
/// start of a line does not cover that line.
fn selected_lines(range: Range<Point>) -> (u32, u32) {
    let first = range.start.row + 1;
    let last = if range.end.column == 0 && range.end.row > range.start.row {
        range.end.row
    } else {
        range.end.row + 1
    };
    (first, last)
}

/// Shows the line comments of the workspace as a block under the last line each comment
/// covers, in every buffer of the editor.
struct LineCommentAddon {
    editor: WeakEntity<Editor>,
    selection_subscription: Option<(Entity<WorkspaceCommentOptions>, Subscription)>,
    workspace_subscription: Option<Subscription>,
    block_ids: Vec<CustomBlockId>,
    folded_comments: HashSet<(CommentStoreName, PathBuf, u32, u64)>,
    _subscriptions: [Subscription; 4],
}

enum LineCommentTargetHighlights {}

impl LineCommentAddon {
    fn comment_options<'a>(&self, cx: &'a App) -> Option<&'a WorkspaceCommentOptions> {
        let (selection, _) = self.selection_subscription.as_ref()?;
        Some(selection.read(cx))
    }
}

impl editor::Addon for LineCommentAddon {
    fn extend_gutter_context_menu(
        &self,
        mut menu: ContextMenu,
        editor: &Editor,
        anchor: Anchor,
        cx: &App,
    ) -> ContextMenu {
        let Some(options) = self.comment_options(cx) else {
            return menu;
        };
        let store_name = options.write_store_name();
        let Some(store) = options.comment_store(store_name) else {
            return menu;
        };
        let Some(line_target) = editor_comment_target(editor, anchor..anchor, cx) else {
            return menu;
        };
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        let selection = editor.selections.newest_anchor();
        let first = selection.start.to_point(&snapshot);
        let last = selection.end.to_point(&snapshot);
        let row = anchor.to_point(&snapshot).row + 1;
        let (first_line, last_line) = selected_lines(first..last);
        let selection_target = (first_line..=last_line)
            .contains(&row)
            .then(|| editor_comment_target(editor, selection.start..selection.end, cx))
            .flatten();
        let existing_comment = line_comment_at(
            store
                .read(cx)
                .comments(&line_target.abs_path.to_string_lossy()),
            line_target.first_line,
            true,
        );
        let mut target = selection_target.unwrap_or_else(|| line_target.clone());
        if let Some(comment) = existing_comment {
            target = line_target;
            target.first_line = comment.line;
            target.sequence = Some(comment.comment_sequence());
            target.last_line = comment.last_line();
        }
        menu = line_comment_menu_entries(
            menu.separator(),
            self.editor.clone(),
            anchor,
            target.clone(),
            store,
            cx,
        );
        if let Some(comment) = existing_comment {
            let done = comment.done;
            if options
                .visible_comment_stores()
                .any(|(name, _)| name == store_name)
                && (!done || options.shows_done_comments())
            {
                let folded = self.folded_comments.contains(&(
                    store_name.clone(),
                    target.abs_path.clone(),
                    comment.line,
                    comment.comment_sequence(),
                ));
                menu =
                    fold_line_comment_entry(menu, self.editor.clone(), store_name, &target, folded);
            }
            let done_editor = self.editor.clone();
            let store = store.clone();
            menu = menu.entry(comment_done_icon(done).1, None, move |window, cx| {
                update_comment_done(&done_editor, &store, &target, !done, window, cx);
            });
        }
        menu
    }

    fn to_any(&self) -> &dyn std::any::Any {
        self
    }

    fn to_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }
}

fn register_editor(editor: &mut Editor, cx: &mut Context<Editor>) {
    let Some(project) = editor.project() else {
        return;
    };
    if !editor.mode().is_full() || !project.read(cx).is_local() {
        return;
    }
    let buffer_subscription =
        cx.subscribe(
            &editor.buffer().clone(),
            |editor, _, event, cx| match event {
                multi_buffer::Event::BufferRangesUpdated { .. }
                | multi_buffer::Event::BuffersRemoved { .. }
                | multi_buffer::Event::FileHandleChanged(_)
                | multi_buffer::Event::Edited { .. } => show_comments(editor, cx),
                _ => {}
            },
        );
    let handle = cx.weak_entity();
    let prompt_subscription = editor.register_action(move |_: &OpenLineComment, window, cx| {
        handle
            .update(cx, |editor, cx| prompt_selected_lines(editor, window, cx))
            .ok();
    });
    let handle = cx.weak_entity();
    let fold_subscription = editor.register_action(move |_: &FoldLineComment, _, cx| {
        handle
            .update(cx, |editor, cx| {
                fold_selected_comment(editor, CommentFold::Folded, cx)
            })
            .ok();
    });
    let handle = cx.weak_entity();
    let unfold_subscription = editor.register_action(move |_: &UnfoldLineComment, _, cx| {
        handle
            .update(cx, |editor, cx| {
                fold_selected_comment(editor, CommentFold::Unfolded, cx)
            })
            .ok();
    });
    editor.register_addon(LineCommentAddon {
        editor: cx.weak_entity(),
        selection_subscription: None,
        workspace_subscription: None,
        block_ids: Vec::new(),
        folded_comments: HashSet::default(),
        _subscriptions: [
            buffer_subscription,
            prompt_subscription,
            fold_subscription,
            unfold_subscription,
        ],
    });
    show_comments(editor, cx);
}

/// An editor is often created inside an update of its workspace, so the store connects
/// in a later effect, when the workspace can be read.
fn connect_store(editor: &mut Editor, cx: &mut Context<Editor>) {
    let Some(project) = editor.project().cloned() else {
        return;
    };
    let Some(stores) = cx
        .try_global::<ProjectWorkspaces>()
        .and_then(|workspaces| workspaces.0.get(&project.entity_id()))
    else {
        return;
    };
    let Some(workspace) = stores.workspace.upgrade() else {
        return;
    };
    let selection = stores.selection.clone();
    let Some(workspace_id) = workspace.read(cx).database_id() else {
        if let Some(addon) = editor.addon_mut::<LineCommentAddon>()
            && addon.workspace_subscription.is_none()
        {
            addon.workspace_subscription = Some(cx.observe(&workspace, |editor, _, cx| {
                connect_store(editor, cx);
            }));
        }
        return;
    };
    let fs = project.read(cx).fs().clone();
    selection.update(cx, |options, cx| {
        options.connect(workspace_id, fs, cx);
    });
    let Some(addon) = editor.addon_mut::<LineCommentAddon>() else {
        return;
    };
    addon.workspace_subscription = None;
    if addon.selection_subscription.is_none() {
        let subscription = cx.observe(&selection, |editor, selection, cx| {
            if let Some(addon) = editor.addon_mut::<LineCommentAddon>() {
                let options = selection.read(cx);
                addon
                    .folded_comments
                    .retain(|(name, path, line, sequence)| {
                        options.comment_store(name).is_some_and(|store| {
                            find_line_comment(
                                store.read(cx).comments(&path.to_string_lossy()),
                                *line,
                                *sequence,
                            )
                            .is_some()
                        })
                    });
            }
            show_comments(editor, cx);
        });
        addon.selection_subscription = Some((selection, subscription));
    }
    show_comments(editor, cx);
}

fn comment_store_selection(
    project: &Entity<project::Project>,
    cx: &App,
) -> Option<Entity<WorkspaceCommentOptions>> {
    cx.try_global::<ProjectWorkspaces>()?
        .0
        .get(&project.entity_id())
        .map(|stores| stores.selection.clone())
}

/// The comment store options of a local workspace, with its stores open.
pub(crate) fn connected_comment_store_selection(
    workspace: &Workspace,
    cx: &mut App,
) -> Option<Entity<WorkspaceCommentOptions>> {
    let project = workspace.project();
    if !project.read(cx).is_local() {
        return None;
    }
    let workspace_id = workspace.database_id()?;
    let selection = comment_store_selection(project, cx)?;
    let fs = project.read(cx).fs().clone();
    selection.update(cx, |options, cx| options.connect(workspace_id, fs, cx));
    Some(selection)
}

fn editor_comment_store(editor: &Editor, cx: &App) -> Option<Entity<CommentStore>> {
    let options = editor.addon::<LineCommentAddon>()?.comment_options(cx)?;
    options.comment_store(options.write_store_name()).cloned()
}

fn show_comments(editor: &mut Editor, cx: &mut Context<Editor>) {
    let Some(addon) = editor.addon::<LineCommentAddon>() else {
        return;
    };
    let Some(options) = addon.comment_options(cx) else {
        let handle = cx.entity().downgrade();
        cx.defer(move |cx| {
            handle.update(cx, connect_store).ok();
        });
        return;
    };
    let show_done = options.shows_done_comments();
    let editor_id = cx.entity_id();
    let workspace = editor
        .workspace()
        .map(|workspace| workspace.downgrade())
        .or_else(|| {
            let project = editor.project()?;
            let stores = cx
                .try_global::<ProjectWorkspaces>()?
                .0
                .get(&project.entity_id())?;
            Some(stores.workspace.clone())
        });
    let snapshot = editor.buffer().read(cx).snapshot(cx);
    let mut blocks = Vec::new();
    let mut target_ranges = Vec::new();
    #[cfg(test)]
    let mut labels = Vec::new();
    for buffer in editor.buffer().read(cx).all_buffers() {
        let buffer = buffer.read(cx);
        let abs_path = buffer
            .file()
            .and_then(|file| file.as_local())
            .map(|file| file.abs_path(cx))
            .or_else(|| {
                let workspace = editor.workspace()?;
                workspace
                    .read(cx)
                    .items_of_type::<CommitView>(cx)
                    .find_map(|view| view.read(cx).working_tree_path(editor_id, buffer, cx))
            });
        let Some(abs_path) = abs_path else {
            continue;
        };
        let path = abs_path.to_string_lossy();
        let buffer = buffer.snapshot();
        let max_row = buffer.max_point().row;
        let excerpts = snapshot
            .excerpts_for_buffer(buffer.remote_id())
            .collect::<Vec<_>>();
        for (store_name, store, comment) in
            options.visible_comment_stores().flat_map(|(name, store)| {
                let comments = store.read(cx).comments(&path);
                comments.iter().map(move |comment| (name, store, comment))
            })
        {
            if comment.done && !show_done {
                continue;
            }
            let row = comment.last_line().saturating_sub(1).min(max_row);
            let first_row = comment.line.saturating_sub(1).min(row);
            let start = buffer.anchor_before(Point::new(first_row, 0));
            let end = buffer.anchor_before(Point::new(row, buffer.line_len(row)));
            let comment_key = (
                store_name.clone(),
                abs_path.clone(),
                comment.line,
                comment.comment_sequence(),
            );
            let done = comment.done;
            let label = (!addon.folded_comments.contains(&comment_key))
                .then(|| multiline_comment_label(comment));
            let height = label.as_ref().map_or(1, |label| {
                u32::try_from(label.split('\n').count()).unwrap_or(u32::MAX)
            });
            let editor = cx.weak_entity();
            let target = CommentTarget {
                abs_path: comment_key.1,
                first_line: comment.line,
                sequence: Some(comment_key.3),
                last_line: comment.last_line(),
                revision: None,
            };
            for excerpt in &excerpts {
                let excerpt = &excerpt.context;
                let start =
                    std::cmp::max_by(start, excerpt.start, |left, right| left.cmp(right, &buffer));
                let end =
                    std::cmp::min_by(end, excerpt.end, |left, right| left.cmp(right, &buffer));
                let start_point = start.to_point(&buffer);
                let end_point = end.to_point(&buffer);
                if start_point > end_point
                    || start_point == end_point
                        && start_point == excerpt.end.to_point(&buffer)
                        && buffer.line_len(start_point.row) != 0
                        && snapshot.as_singleton().is_none()
                {
                    continue;
                }
                let Some(visible) = snapshot.anchor_range_in_buffer(start..end) else {
                    continue;
                };
                let anchor = visible.end;
                let end = if buffer.line_len(row) == 0 && row < max_row {
                    let next_line = buffer.anchor_before(Point::new(row + 1, 0));
                    if next_line.cmp(&excerpt.end, &buffer).is_le() {
                        snapshot.anchor_in_buffer(next_line).unwrap_or(anchor)
                    } else {
                        anchor
                    }
                } else if buffer.line_len(row) == 0 && snapshot.as_singleton().is_some() {
                    Anchor::Max
                } else {
                    anchor
                };
                target_ranges.push(visible.start..end);
                #[cfg(test)]
                labels.push(label.clone());
                let editor = editor.clone();
                let target = target.clone();
                let label = label.clone();
                let store = store.clone();
                let store_name = store_name.clone();
                let workspace = workspace.clone();
                let comment_text = OnceLock::new();
                blocks.push(BlockProperties {
                    placement: BlockPlacement::Below(anchor),
                    height: Some(height),
                    style: BlockStyle::Sticky,
                    render: Arc::new(move |cx| {
                        let text = label.as_ref().map(|label| {
                            let text = comment_text.get_or_init(|| new_comment_text(label, cx.app));
                            render_comment_text(text.clone(), &workspace, &target.abs_path, cx)
                        });
                        render_comment(
                            text,
                            done,
                            &editor,
                            anchor,
                            &target,
                            (&store_name, &store),
                            cx,
                        )
                    }),
                    priority: 1,
                });
            }
        }
    }

    let Some(addon) = editor.addon_mut::<LineCommentAddon>() else {
        return;
    };
    let old_block_ids = std::mem::take(&mut addon.block_ids);
    editor.clear_row_highlights::<LineCommentTargetHighlights>();
    editor.remove_blocks(old_block_ids.into_iter().collect::<HashSet<_>>(), None, cx);
    let block_ids = editor.insert_blocks(blocks, None, cx);
    for range in target_ranges {
        editor.highlight_rows::<LineCommentTargetHighlights>(
            range,
            |cx| Color::Info.color(cx).alpha(0.22),
            RowHighlightOptions::default(),
            cx,
        );
    }
    #[cfg(test)]
    for (block_id, label) in block_ids.iter().zip(labels) {
        editor::test::set_block_content_for_tests(&cx.entity(), *block_id, cx, move |_| {
            label
                .as_ref()
                .map_or_else(|| " ".to_string(), |label| format!("{label} "))
        });
    }
    if let Some(addon) = editor.addon_mut::<LineCommentAddon>() {
        addon.block_ids = block_ids;
    }
}

fn prompt_diff_comment(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(split) = workspace
        .active_item_as::<SplittableEditor>(cx)
        .or_else(|| {
            workspace
                .active_item_as::<SoloDiffView>(cx)
                .map(|view| view.read(cx).diff_editor().clone())
        })
    else {
        cx.propagate();
        return;
    };
    let result = diff_comment_target(workspace, &split, cx);
    let Some((editor, anchor, target)) = result.notify_err(workspace, cx) else {
        return;
    };
    let task = editor.update(cx, |editor, cx| {
        prompt_line_comment(editor, anchor, target, window, cx)
    });
    task.detach_and_notify_err(cx.weak_entity(), window, cx);
}

fn clear_line_comment_store(
    workspace: &mut Workspace,
    _: &ClearLineCommentStore,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(WriteStore {
        name: store_name,
        store,
        comment_count,
        ..
    }) = write_store(workspace, cx)
    else {
        return;
    };
    let answer = window.prompt(
        gpui::PromptLevel::Warning,
        &format!("Clear {comment_count} line comments from the store {store_name}?"),
        Some("You cannot undo this."),
        &["Clear", "Cancel"],
        cx,
    );
    let task = cx.spawn(async move |_, cx| {
        if answer.await? != 0 {
            return Ok(());
        }
        store
            .update(cx, |store, cx| store.clear_comments(None, cx))
            .await
            .map(drop)
    });
    task.detach_and_notify_err(cx.weak_entity(), window, cx);
}

fn delete_line_comment_store(
    workspace: &mut Workspace,
    _: &DeleteLineCommentStore,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(WriteStore {
        selection,
        name: store_name,
        store,
        comment_count,
    }) = write_store(workspace, cx)
    else {
        return;
    };
    let default_store = CommentStoreName::default();
    if store_name == default_store {
        let refusal: Task<Result<()>> = Task::ready(Err(anyhow::anyhow!(
            "The default line comment store cannot be deleted. Clear it, or select a named store to delete."
        )));
        refusal.detach_and_notify_err(cx.weak_entity(), window, cx);
        return;
    }
    let answer = window.prompt(
        gpui::PromptLevel::Warning,
        &format!("Delete the store {store_name} with its {comment_count} line comments?"),
        Some("New line comments go to the default store. You cannot undo this."),
        &["Delete", "Cancel"],
        cx,
    );
    let task = cx.spawn(async move |_, cx| {
        if answer.await? != 0 {
            return Ok(());
        }
        store
            .update(cx, |store, cx| store.delete_store_file(cx))
            .await?;
        selection.update(cx, |options, cx| options.set_write_store(default_store, cx));
        anyhow::Ok(())
    });
    task.detach_and_notify_err(cx.weak_entity(), window, cx);
}

/// The store for new line comments of a local workspace, with its comment count.
struct WriteStore {
    selection: Entity<WorkspaceCommentOptions>,
    name: CommentStoreName,
    store: Entity<CommentStore>,
    comment_count: usize,
}

fn write_store(workspace: &mut Workspace, cx: &mut Context<Workspace>) -> Option<WriteStore> {
    let selection = connected_comment_store_selection(workspace, cx)?;
    let options = selection.read(cx);
    let name = options.write_store_name().clone();
    let store = options.comment_store(&name).cloned()?;
    let comment_count = store.read(cx).all_comments().count();
    Some(WriteStore {
        selection,
        name,
        store,
        comment_count,
    })
}

fn diff_comment_target(
    workspace: &Workspace,
    split: &Entity<SplittableEditor>,
    cx: &mut App,
) -> Result<(Entity<Editor>, Anchor, CommentTarget)> {
    anyhow::ensure!(
        workspace.project().read(cx).is_local(),
        "Diff comments require a local project"
    );
    let split = split.read(cx);
    let editor = split.focused_editor().clone();
    let rhs = split.rhs_editor().clone();
    let view = editor.read(cx);
    let buffer = view.buffer().read(cx);
    let snapshot = buffer.snapshot(cx);
    let selection = view.selections.newest_anchor();
    let anchor = selection.start;
    let (source, range) = snapshot
        .range_to_buffer_range(
            selection.start.to_point(&snapshot)..selection.end.to_point(&snapshot),
        )
        .context("Select lines from one side of one file")?;
    let main_id = anchor.buffer_id().unwrap_or(source.remote_id());
    let rhs_id = buffer
        .diff_for(main_id)
        .map_or(main_id, |diff| diff.read(cx).buffer_id);
    let document = rhs
        .read(cx)
        .buffer()
        .read(cx)
        .buffer(rhs_id)
        .context("Cannot find the diff file")?;
    let document = document.read(cx);
    let file = document.file().context("The diff has no file path")?;
    let (path, revision) = if let Some(commit) = workspace.active_item_as::<CommitView>(cx) {
        let commit = commit.read(cx);
        let path = commit
            .working_tree_path(rhs.entity_id(), document, cx)
            .context("The commit diff has no working tree path")?;
        let revision = if source.remote_id() == rhs_id
            && !matches!(file.disk_state(), DiskState::Historic { was_deleted: true })
        {
            commit.commit_sha().to_string()
        } else {
            format!("{}^", commit.commit_sha())
        };
        (path, Some(revision))
    } else {
        (
            source
                .file()
                .and_then(|source_file| source_file.as_local())
                .or_else(|| file.as_local())
                .context("The diff has no local file path")?
                .abs_path(cx),
            None,
        )
    };
    let (first_line, last_line) = selected_lines(range);
    let target = CommentTarget {
        abs_path: path,
        first_line,
        sequence: None,
        last_line,
        revision,
    };
    Ok((editor, anchor, target))
}

/// Handles the action for a buffer of a project file. Other buffers, such as the files of
/// a past commit, go on to the handler of the view that shows them.
fn prompt_selected_lines(editor: &mut Editor, window: &mut Window, cx: &mut Context<Editor>) {
    let selection = *editor.selections.newest_anchor();
    let Some(target) = editor_comment_target(editor, selection.start..selection.end, cx) else {
        cx.propagate();
        return;
    };
    let task = prompt_line_comment(editor, selection.start, target, window, cx);
    editor.detach_and_notify_err(task, window, cx);
}

fn editor_comment_target(editor: &Editor, range: Range<Anchor>, cx: &App) -> Option<CommentTarget> {
    let snapshot = editor.buffer().read(cx).snapshot(cx);
    let range = range.start.to_point(&snapshot)..range.end.to_point(&snapshot);
    let (buffer, range) = snapshot.range_to_buffer_range(range)?;
    let file = project::File::from_dyn(buffer.file())?;
    let (first_line, last_line) = selected_lines(range);
    Some(CommentTarget {
        abs_path: file.abs_path(cx),
        first_line,
        sequence: None,
        last_line,
        revision: None,
    })
}

fn line_comment_at(
    comments: &[LineComment],
    line: u32,
    include_done: bool,
) -> Option<&LineComment> {
    comments
        .iter()
        .filter(|comment| {
            (include_done || !comment.done) && comment.line <= line && line <= comment.last_line()
        })
        .max_by_key(|comment| (comment.line, comment.comment_sequence()))
}

fn find_line_comment(comments: &[LineComment], line: u32, sequence: u64) -> Option<&LineComment> {
    comments
        .iter()
        .find(|comment| comment.line == line && comment.comment_sequence() == sequence)
}

fn fold_selected_comment(editor: &mut Editor, fold: CommentFold, cx: &mut Context<Editor>) {
    let anchor = editor.selections.newest_anchor().start;
    let Some(mut target) = editor_comment_target(editor, anchor..anchor, cx) else {
        return;
    };
    let Some(addon) = editor.addon::<LineCommentAddon>() else {
        return;
    };
    let Some(options) = addon.comment_options(cx) else {
        return;
    };
    let path = target.abs_path.to_string_lossy();
    let Some((store_name, comment)) = options
        .visible_comment_stores()
        .filter_map(|(name, store)| {
            line_comment_at(
                store.read(cx).comments(&path),
                target.first_line,
                options.shows_done_comments(),
            )
            .map(|comment| (name, comment))
        })
        .max_by_key(|(name, _)| *name == options.write_store_name())
    else {
        return;
    };
    let store_name = store_name.clone();
    target.first_line = comment.line;
    target.sequence = Some(comment.comment_sequence());
    set_line_comment_fold(editor, &store_name, &target, fold, cx);
}

fn set_line_comment_fold(
    editor: &mut Editor,
    store_name: &CommentStoreName,
    target: &CommentTarget,
    fold: CommentFold,
    cx: &mut Context<Editor>,
) {
    let Some(addon) = editor.addon_mut::<LineCommentAddon>() else {
        return;
    };
    let Some(sequence) = target.sequence else {
        return;
    };
    let key = (
        store_name.clone(),
        target.abs_path.clone(),
        target.first_line,
        sequence,
    );
    let changed = match fold {
        CommentFold::Folded => addon.folded_comments.insert(key),
        CommentFold::Unfolded => addon.folded_comments.remove(&key),
    };
    if !changed {
        return;
    }
    show_comments(editor, cx);
}

fn comment_prompt_anchor(editor: &Editor, anchor: Anchor, last_line: u32, cx: &App) -> Anchor {
    let snapshot = editor.buffer().read(cx).snapshot(cx);
    let point = anchor.to_point(&snapshot);
    let Some((buffer, source_point)) = snapshot.point_to_buffer_point(point) else {
        return anchor;
    };
    let row = last_line.saturating_sub(1).min(buffer.max_point().row);
    let end = Point::new(row, buffer.line_len(row));
    if let Some((excerpt_buffer, excerpt)) = snapshot.excerpt_containing(anchor..anchor)
        && buffer.remote_id() == excerpt_buffer.remote_id()
    {
        let end = end.min(excerpt.context.end.to_point(buffer));
        return snapshot
            .anchor_in_buffer(buffer.anchor_before(end))
            .unwrap_or(anchor);
    }

    let row = point
        .row
        .saturating_add(end.row.saturating_sub(source_point.row));
    let projected_end = Point::new(row, end.column);
    if snapshot
        .point_to_buffer_point(projected_end)
        .is_some_and(|(source, point)| source.remote_id() == buffer.remote_id() && point == end)
    {
        snapshot.anchor_before(projected_end)
    } else {
        anchor
    }
}

fn prompt_line_comment(
    editor: &mut Editor,
    anchor: Anchor,
    target: CommentTarget,
    window: &mut Window,
    cx: &mut Context<Editor>,
) -> Task<anyhow::Result<()>> {
    let Some(store) = editor_comment_store(editor, cx) else {
        return Task::ready(Err(anyhow::anyhow!("Line comments need a saved workspace")));
    };
    prompt_store_comment(
        editor,
        anchor,
        target,
        store,
        CommentPrompt::Open,
        window,
        cx,
    )
}

fn prompt_store_comment(
    editor: &mut Editor,
    anchor: Anchor,
    mut target: CommentTarget,
    store: Entity<CommentStore>,
    prompt: CommentPrompt,
    window: &mut Window,
    cx: &mut Context<Editor>,
) -> Task<anyhow::Result<()>> {
    if !store.read(cx).is_loaded() {
        return Task::ready(Err(anyhow::anyhow!("The line comment store is not ready")));
    }
    let path = target.abs_path.to_string_lossy().into_owned();
    let comments = store.read(cx).comments(&path);
    let selected = if let Some(sequence) = target.sequence {
        let Some(comment) = find_line_comment(comments, target.first_line, sequence) else {
            return Task::ready(Err(anyhow::anyhow!(
                "Find the selected line comment at {path}:{} with sequence {sequence}",
                target.first_line
            )));
        };
        Some(comment)
    } else {
        line_comment_at(comments, target.first_line, false)
    };
    let original = match prompt {
        CommentPrompt::Open => selected.cloned(),
        CommentPrompt::FollowUp => {
            let Some(comment) = selected.filter(|comment| comment.done) else {
                return Task::ready(Err(anyhow::anyhow!(
                    "Mark the line comment at {path}:{} done before you add a follow-up",
                    target.first_line
                )));
            };
            target.revision = comment_revision(&comment.text).map(str::to_owned);
            None
        }
    };
    let mut comment = original.clone().unwrap_or_else(|| LineComment {
        line: target.first_line,
        sequence: None,
        end_line: (target.last_line > target.first_line).then_some(target.last_line),
        text: String::new(),
        done: false,
        orphaned: false,
        author: Author::Human,
    });
    let anchor = comment_prompt_anchor(editor, anchor, comment.last_line(), cx);
    let (sender, receiver) = async_channel::bounded(1);
    editor.show_inline_multiline_prompt(
        BlockPlacement::Below(anchor),
        "Comment…",
        &comment.text,
        sender,
        window,
        cx,
    );
    cx.spawn(async move |_, cx| {
        let Ok(Some(text)) = receiver.recv().await else {
            return Ok(());
        };
        let revision = comment_revision(&comment.text).or(target.revision.as_deref());
        comment.text = with_revision(text.trim(), revision);
        let line = comment.line;
        let Some(mut original) = original else {
            if comment.text.is_empty() {
                return Ok(());
            }
            return store
                .update(cx, |store, cx| store.add_comment(&path, comment, cx))
                .await
                .map(drop)
                .with_context(|| format!("Add the selected line comment at {path}:{line}"));
        };
        store
            .update(cx, |store, cx| {
                let Some(current) = store.comments(&path).iter().find(|current| {
                    current.line == comment.line && current.sequence == comment.sequence
                }) else {
                    return Task::ready(Err(anyhow::anyhow!(
                        "The edited line comment no longer exists"
                    )));
                };
                original.done = current.done;
                if *current != original {
                    return Task::ready(Err(anyhow::anyhow!(
                        "The line comment changed while the editor was open"
                    )));
                }
                comment.done = current.done;
                store.save_comment_change(
                    &path,
                    comment.line,
                    Some(current.clone()),
                    (!comment.text.is_empty()).then_some(comment),
                    cx,
                )
            })
            .await
            .map(drop)
            .with_context(|| format!("Save the selected line comment at {path}:{line}"))
    })
}

/// A comment written on a past commit names that commit at the end, because the store
/// keeps the line as a line of the working tree.
const COMMENT_REVISION_PREFIX: &str = "\n\nread on ";

fn comment_revision(text: &str) -> Option<&str> {
    let (_, revision) = text.rsplit_once(COMMENT_REVISION_PREFIX)?;
    let hash = revision_commit(revision);
    (matches!(hash.len(), 40 | 64) && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then_some(revision)
}

/// The commit of a comment read on a past commit. A revision that ends in `^` names the
/// old side of that commit's diff.
fn comment_commit(text: &str) -> Option<&str> {
    comment_revision(text).map(revision_commit)
}

fn revision_commit(revision: &str) -> &str {
    revision.strip_suffix('^').unwrap_or(revision)
}

fn with_revision(text: &str, revision: Option<&str>) -> String {
    let Some(revision) = revision else {
        return text.to_string();
    };
    let read_on = format!("{COMMENT_REVISION_PREFIX}{revision}");
    if text.is_empty() || text.ends_with(&read_on) {
        text.to_string()
    } else {
        format!("{text}{read_on}")
    }
}

fn comment_label(comment: &LineComment) -> SharedString {
    multiline_comment_label(comment).replace('\n', " ").into()
}

fn multiline_comment_label(comment: &LineComment) -> SharedString {
    let author = match comment.author {
        Author::Human => "",
        Author::Agent => "Claude: ",
    };
    let orphaned = if comment.orphaned { " (orphaned)" } else { "" };
    format!("{author}{}{orphaned}", comment.text).into()
}

fn comment_done_icon(done: bool) -> (IconName, &'static str) {
    if done {
        (IconName::ChatFilled, "Reopen Comment")
    } else {
        (IconName::Chat, "Mark Comment Done")
    }
}

fn line_comment_menu_entries(
    menu: ContextMenu,
    editor: WeakEntity<Editor>,
    anchor: Anchor,
    target: CommentTarget,
    store: &Entity<CommentStore>,
    cx: &App,
) -> ContextMenu {
    let label = if target.sequence.is_some() {
        "Edit Line Comment"
    } else {
        "Open Line Comment"
    };
    let path = target.abs_path.to_string_lossy().into_owned();
    let comment = target.sequence.and_then(|sequence| {
        find_line_comment(store.read(cx).comments(&path), target.first_line, sequence)
    });
    let prompt_entry = |menu: ContextMenu, label, prompt| {
        let editor = editor.clone();
        let target = target.clone();
        let store = store.clone();
        menu.entry(label, None, move |window, cx| {
            editor
                .update(cx, |editor, cx| {
                    let task = prompt_store_comment(
                        editor,
                        anchor,
                        target.clone(),
                        store.clone(),
                        prompt,
                        window,
                        cx,
                    );
                    editor.detach_and_notify_err(task, window, cx);
                })
                .ok();
        })
    };
    let comments = store.read(cx).comments(&path);
    let can_add_follow_up = comment.is_some_and(|comment| {
        comment.done
            && !comments
                .iter()
                .any(|other| other.line == comment.line && !other.done)
    });
    let menu = if can_add_follow_up {
        prompt_entry(menu, "Add Follow-up", CommentPrompt::FollowUp)
    } else {
        menu
    };
    let menu = prompt_entry(menu, label, CommentPrompt::Open);
    let Some(comment) = comment else {
        return menu;
    };
    let original = comment.clone();
    let store = store.clone();
    menu.entry("Delete Line Comment", None, move |window, cx| {
        editor
            .update(cx, |editor, cx| {
                let task = store.update(cx, |store, cx| {
                    store.save_comment_change(
                        &path,
                        original.line,
                        Some(original.clone()),
                        None,
                        cx,
                    )
                });
                editor.detach_and_notify_err(task, window, cx);
            })
            .ok();
    })
}

fn fold_line_comment_entry(
    menu: ContextMenu,
    editor: WeakEntity<Editor>,
    store_name: &CommentStoreName,
    target: &CommentTarget,
    folded: bool,
) -> ContextMenu {
    let (label, fold) = if folded {
        ("Unfold Line Comment", CommentFold::Unfolded)
    } else {
        ("Fold Line Comment", CommentFold::Folded)
    };
    let target = target.clone();
    let store_name = store_name.clone();
    menu.entry(label, None, move |_, cx| {
        editor
            .update(cx, |editor, cx| {
                set_line_comment_fold(editor, &store_name, &target, fold, cx);
            })
            .ok();
    })
}

fn render_comment(
    text: Option<AnyElement>,
    done: bool,
    editor: &WeakEntity<Editor>,
    anchor: Anchor,
    target: &CommentTarget,
    (store_name, store): (&CommentStoreName, &Entity<CommentStore>),
    cx: &mut BlockContext,
) -> AnyElement {
    let done_editor = editor.clone();
    let fold_editor = editor.clone();
    let menu_editor = editor.clone();
    let store = store.clone();
    let done_store = store.clone();
    let store_name = store_name.clone();
    let fold_store_name = store_name.clone();
    let target = target.clone();
    let folded = text.is_none();
    let gutter = cx.margins.gutter;
    let (icon, done_action) = comment_done_icon(done);
    let done_target = target.clone();
    let button = IconButton::new("toggle-line-comment", icon)
        .icon_size(IconSize::XSmall)
        .size(ButtonSize::None)
        .icon_color(Color::Warning)
        .aria_label(done_action)
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            update_comment_done(&done_editor, &done_store, &done_target, !done, window, cx);
        });
    let fold_target = target.clone();
    let fold = Disclosure::new("line-comment-fold", !folded)
        .toggle_state(folded)
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            fold_editor
                .update(cx, |editor, cx| {
                    let fold = if folded {
                        CommentFold::Unfolded
                    } else {
                        CommentFold::Folded
                    };
                    set_line_comment_fold(editor, &fold_store_name, &fold_target, fold, cx);
                })
                .ok();
        });
    let menu = right_click_menu(cx.block_id)
        .trigger(move |_, _, _| {
            h_flex()
                .child(
                    div()
                        .debug_selector(move || {
                            if done {
                                "done-line-comment"
                            } else {
                                "open-line-comment"
                            }
                            .to_string()
                        })
                        .child(button),
                )
                .child(
                    h_flex()
                        .debug_selector(move || {
                            if folded {
                                "unfold-line-comment"
                            } else {
                                "fold-line-comment"
                            }
                            .to_string()
                        })
                        .min_w(gutter.fold_area_width())
                        .justify_center()
                        .child(fold),
                )
        })
        .menu(move |window, cx| {
            let editor = menu_editor.clone();
            let target = target.clone();
            ContextMenu::build(window, cx, |menu, _, cx| {
                let menu = line_comment_menu_entries(
                    menu.header(store_name.to_string()),
                    editor.clone(),
                    anchor,
                    target.clone(),
                    &store,
                    cx,
                );
                fold_line_comment_entry(menu, editor, &store_name, &target, folded)
            })
        });
    let line_height = cx.line_height;
    h_flex()
        .w_full()
        .items_start()
        .bg(Color::Warning.color(cx).alpha(0.19))
        .child(
            h_flex()
                .h(line_height)
                .flex_shrink_0()
                .when(gutter.width > gpui::Pixels::ZERO, |gutter_slot| {
                    gutter_slot.w(gutter.full_width()).justify_end()
                })
                .child(menu),
        )
        .children(text)
        .into_any_element()
}

fn update_comment_done(
    editor: &WeakEntity<Editor>,
    store: &Entity<CommentStore>,
    target: &CommentTarget,
    done: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(sequence) = target.sequence else {
        return;
    };
    editor
        .update(cx, |editor, cx| {
            let task = store.update(cx, |store, cx| {
                store.set_comment_status(
                    &target.abs_path.to_string_lossy(),
                    target.first_line,
                    Some(sequence),
                    CommentStatus::from(done),
                    cx,
                )
            });
            editor.detach_and_notify_err(task, window, cx);
        })
        .ok();
}
