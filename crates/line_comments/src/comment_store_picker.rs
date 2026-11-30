use std::sync::Arc;

use fuzzy_nucleo::{StringMatch, StringMatchCandidate, match_strings};
use gpui::{App, Context, DismissEvent, Entity, Task, Window};
use picker::{Picker, PickerDelegate};
use ui::{HighlightedLabel, ListItem, ListItemSpacing, prelude::*};

use workspace::Workspace;

use crate::{
    CommentStoreName, SelectLineCommentStore, WorkspaceCommentOptions, comment_store_selection,
};

pub(crate) fn select_line_comment_store(
    workspace: &mut Workspace,
    _: &SelectLineCommentStore,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project = workspace.project();
    if !project.read(cx).is_local() {
        return;
    }
    let Some(workspace_id) = workspace.database_id() else {
        return;
    };
    let Some(selection) = comment_store_selection(project, cx) else {
        return;
    };
    let fs = project.read(cx).fs().clone();
    selection.update(cx, |options, cx| options.connect(workspace_id, fs, cx));
    open_comment_store_picker(
        workspace,
        CommentStorePickerMode::Write,
        selection,
        window,
        cx,
    );
}

#[derive(Clone, Copy)]
pub(crate) enum CommentStorePickerMode {
    Visibility,
    Write,
}

impl CommentStorePickerMode {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Visibility => "Show stores",
            Self::Write => "Write to",
        }
    }
}

pub(crate) fn open_comment_store_picker(
    workspace: &mut Workspace,
    mode: CommentStorePickerMode,
    selection: Entity<WorkspaceCommentOptions>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    workspace.toggle_modal(window, cx, move |window, cx| {
        cx.observe_in(
            &selection,
            window,
            |picker: &mut Picker<CommentStorePicker>, _, window, cx| {
                picker.refresh(window, cx);
            },
        )
        .detach();
        let supports_reopen = false;
        Picker::uniform_list(
            CommentStorePicker {
                mode,
                selection,
                matches: Vec::new(),
                selected_index: 0,
            },
            window,
            cx,
        )
        .initial_width(rems(20.))
        .reopenable(supports_reopen, cx)
    });
}

struct CommentStorePicker {
    mode: CommentStorePickerMode,
    selection: Entity<WorkspaceCommentOptions>,
    matches: Vec<(Option<CommentStoreName>, StringMatch)>,
    selected_index: usize,
}

impl PickerDelegate for CommentStorePicker {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "comment stores"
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
        "Search comment stores…".into()
    }

    fn update_matches(
        &mut self,
        query: String,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let options = self.selection.read(cx);
        let all_stores = matches!(self.mode, CommentStorePickerMode::Visibility)
            .then_some(None::<&CommentStoreName>);
        let names: Vec<_> = all_stores
            .into_iter()
            .chain(options.store_names().map(Some))
            .collect();
        let candidates: Vec<_> = names
            .iter()
            .enumerate()
            .map(|(index, name)| {
                let label = name.map_or_else(|| "All stores".into(), ToString::to_string);
                StringMatchCandidate::new(index, label)
            })
            .collect();
        self.matches = match_strings(&candidates, &query, Default::default())
            .into_iter()
            .filter_map(|matched| Some((names.get(matched.candidate_id)?.cloned(), matched)))
            .collect();
        if matches!(self.mode, CommentStorePickerMode::Write)
            && let Ok(name) = query.parse::<CommentStoreName>()
            && options.comment_store(&name).is_none()
        {
            self.matches.push((
                Some(name.clone()),
                StringMatch {
                    candidate_id: names.len(),
                    score: 0.,
                    positions: Vec::new(),
                    string: format!("New store: {name}").into(),
                },
            ));
        }
        self.selected_index = self
            .selected_index
            .min(self.matches.len().saturating_sub(1));
        Task::ready(())
    }

    fn confirm(&mut self, _: bool, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some((name, _)) = self.matches.get(self.selected_index) else {
            return;
        };
        match self.mode {
            CommentStorePickerMode::Visibility => {
                self.selection.update(cx, |options, cx| {
                    options.select_visible_store(name.as_ref(), cx);
                });
            }
            CommentStorePickerMode::Write => {
                if let Some(name) = name {
                    self.selection
                        .update(cx, |options, cx| options.set_write_store(name.clone(), cx));
                }
                cx.emit(DismissEvent);
            }
        }
    }

    fn dismissed(&mut self, _: &mut Window, _: &mut Context<Picker<Self>>) {}

    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<ListItem> {
        let (name, label) = self.matches.get(index)?;
        let options = self.selection.read(cx);
        let checked = match self.mode {
            CommentStorePickerMode::Visibility => match (name, &options.visible_stores) {
                (None, None) => true,
                (Some(name), Some(stores)) => stores.contains(name),
                _ => false,
            },
            CommentStorePickerMode::Write => name.as_ref() == Some(options.write_store_name()),
        };
        let inset_row = true;
        Some(
            ListItem::new(index)
                .spacing(ListItemSpacing::Sparse)
                .inset(inset_row)
                .toggle_state(selected)
                .child(
                    HighlightedLabel::new(label.string.clone(), label.positions.clone()).truncate(),
                )
                .end_slot::<Icon>(
                    checked.then(|| Icon::new(IconName::Check).size(IconSize::Small)),
                ),
        )
    }
}
