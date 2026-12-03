use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Context as _;
use editor::Editor;
use fuzzy_nucleo::{StringMatchCandidate, match_strings};
use git_ui::commit_view::{CommitView, CommitViewOptions};
use gpui::{App, Context, DismissEvent, Entity, Task, WeakEntity, Window};
use language::Point;
use picker::{Picker, PickerDelegate, PreviewUpdate};
use ui::{HighlightedLabel, ListItem, ListItemSpacing, prelude::*};
use util::ResultExt as _;
use workspace::{Workspace, notifications::NotifyTaskExt as _};

use crate::{
    CommentStoreName, LineComment, ListLineComments, WorkspaceCommentOptions, comment_label,
    comment_commit, comment_store_selection,
};

pub(crate) fn list_line_comments(
    workspace: &mut Workspace,
    _: &ListLineComments,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project = workspace.project().clone();
    if !project.read(cx).is_local() {
        return;
    }
    let Some(workspace_id) = workspace.database_id() else {
        return;
    };
    let Some(selection) = comment_store_selection(&project, cx) else {
        return;
    };
    let fs = project.read(cx).fs().clone();
    selection.update(cx, |options, cx| options.connect(workspace_id, fs, cx));
    let workspace_handle = cx.weak_entity();
    workspace.toggle_modal(window, cx, move |window, cx| {
        cx.observe_in(
            &selection,
            window,
            |picker: &mut Picker<LineCommentPicker>, _, window, cx| {
                picker.refresh(window, cx);
            },
        )
        .detach();
        let delegate = LineCommentPicker {
            workspace: workspace_handle,
            selection,
            matches: Vec::new(),
            selected_index: 0,
        };
        let preview = picker_preview::editor_preview(project, window, cx);
        Picker::uniform_list_with_preview(delegate, preview, window, cx).reopenable(false, cx)
    });
}

pub(crate) struct LineCommentMatch {
    pub(crate) store: CommentStoreName,
    pub(crate) path: PathBuf,
    pub(crate) line: u32,
    pub(crate) sequence: u64,
    pub(crate) text: SharedString,
    pub(crate) done: bool,
    label: SharedString,
    positions: Vec<usize>,
}

pub(crate) fn match_line_comments(
    options: &WorkspaceCommentOptions,
    query: &str,
    label: fn(&LineComment) -> SharedString,
    cx: &App,
) -> Vec<LineCommentMatch> {
    let locations: Vec<_> = options
        .visible_comment_stores()
        .flat_map(|(name, store)| {
            store
                .read(cx)
                .all_comments()
                .map(move |(path, comment)| (name, path, comment))
        })
        .collect();
    let candidates: Vec<_> = locations
        .iter()
        .enumerate()
        .map(|(index, (_, _, comment))| StringMatchCandidate::new(index, label(comment)))
        .collect();
    match_strings(&candidates, query, Default::default())
        .into_iter()
        .filter_map(|matched| {
            let &(store, path, comment) = locations.get(matched.candidate_id)?;
            Some(LineCommentMatch {
                store: store.clone(),
                path: path.into(),
                line: comment.line,
                sequence: comment.comment_sequence(),
                text: comment.text.as_str().into(),
                done: comment.done,
                label: matched.string,
                positions: matched.positions,
            })
        })
        .collect()
}

impl LineCommentMatch {
    fn highlighted_comment(&self) -> HighlightedLabel {
        HighlightedLabel::new(self.label.clone(), self.positions.clone())
    }

    pub(crate) fn comment_first_line(&self) -> HighlightedLabel {
        let first_line = self.label.lines().next().unwrap_or_default();
        let positions = self
            .positions
            .iter()
            .copied()
            .filter(|position| *position < first_line.len())
            .collect();
        HighlightedLabel::new(first_line, positions)
    }

    pub(crate) fn render_comment_match(&self, index: usize, selected: bool) -> ListItem {
        ListItem::new(index)
            .spacing(ListItemSpacing::Sparse)
            .inset(true)
            .toggle_state(selected)
            .start_slot::<Icon>(Some(Icon::new(IconName::Chat).color(Color::Info)))
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .child(self.highlighted_comment().truncate())
                    .child(
                        Label::new(format!(
                            "{}:{} · {}",
                            self.path.display(),
                            self.line,
                            self.store
                        ))
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .truncate_start(),
                    ),
            )
    }
}

/// A comment read on a past commit opens the diff of that commit; any other comment opens its file.
pub(crate) fn open_comment_location<T: 'static>(
    workspace: WeakEntity<Workspace>,
    path: PathBuf,
    line: u32,
    text: &str,
    focus: bool,
    window: &mut Window,
    cx: &mut Context<T>,
) {
    if let Some(commit) = comment_commit(text) {
        let opened = open_comment_commit(workspace.clone(), &path, commit, window, cx);
        if let Err(error) = opened {
            workspace
                .update(cx, |workspace, cx| workspace.show_error(error, cx))
                .log_err();
        }
        return;
    }
    let point = Point::new(line.saturating_sub(1), 0);
    let workspace_handle = workspace.clone();
    let task = cx.spawn_in(window, async move |_, cx| {
        let project = workspace.read_with(cx, |workspace, _| workspace.project().clone())?;
        let buffer = project
            .update(cx, |project, cx| project.open_local_buffer(path, cx))
            .await?;
        let editor = workspace.update_in(cx, |workspace, window, cx| {
            workspace.open_project_item::<Editor>(None, buffer, true, true, true, focus, window, cx)
        })?;
        editor.update_in(cx, |editor, window, cx| {
            editor.go_to_singleton_buffer_point(point, window, cx);
        })?;
        anyhow::Ok(())
    });
    task.detach_and_notify_err(workspace_handle, window, cx);
}

fn open_comment_commit<T: 'static>(
    workspace: WeakEntity<Workspace>,
    path: &Path,
    commit: &str,
    window: &mut Window,
    cx: &mut Context<T>,
) -> anyhow::Result<()> {
    let (repository, repo_path) = workspace
        .read_with(cx, |workspace, cx| {
            let project = workspace.project().read(cx);
            let project_path = project.find_project_path(path, cx)?;
            project
                .git_store()
                .read(cx)
                .repository_and_path_for_project_path(&project_path, cx)
        })?
        .with_context(|| {
            format!(
                "Open the diff of commit {commit}: {} is not in a repository of this project",
                path.display()
            )
        })?;
    CommitView::open(
        commit.to_owned(),
        repository.downgrade(),
        workspace,
        CommitViewOptions {
            reveal_file: Some(repo_path),
            ..CommitViewOptions::default()
        },
        window,
        cx,
    );
    Ok(())
}

struct LineCommentPicker {
    workspace: WeakEntity<Workspace>,
    selection: Entity<WorkspaceCommentOptions>,
    matches: Vec<LineCommentMatch>,
    selected_index: usize,
}

impl PickerDelegate for LineCommentPicker {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "line comments"
    }

    fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(&mut self, index: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected_index = index;
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        "Search for a line comment…".into()
    }

    fn update_matches(
        &mut self,
        query: String,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        self.matches = match_line_comments(self.selection.read(cx), &query, comment_label, cx);
        self.selected_index = 0;
        Task::ready(())
    }

    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(selected) = self.matches.get(self.selected_index) else {
            return;
        };
        cx.emit(DismissEvent);
        open_comment_location(
            self.workspace.clone(),
            selected.path.clone(),
            selected.line,
            &selected.text,
            !secondary,
            window,
            cx,
        );
    }

    fn dismissed(&mut self, _: &mut Window, _: &mut Context<Picker<Self>>) {}

    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<ListItem> {
        let comment = self.matches.get(index)?;
        Some(comment.render_comment_match(index, selected))
    }

    fn try_get_preview_data_for_match(&self, _: &App) -> Option<PreviewUpdate> {
        let comment = self.matches.get(self.selected_index)?;
        Some(PreviewUpdate::from_path(comment.path.clone()))
    }
}
