use std::{ops::Range, path::Path};

use anyhow::Context as _;
use editor::{Editor, display_map::BlockContext};
use gpui::{AnyElement, App, AppContext as _, Entity, WeakEntity, Window};
use markdown::{Markdown, MarkdownElement, MarkdownFont, MarkdownStyle};
use ui::prelude::*;
use util::paths::PathWithPosition;
use workspace::{
    OpenOptions, OpenVisible, Workspace,
    notifications::NotifyTaskExt as _,
    path_link::{PathMatching, resolve_open_target},
};

pub(crate) fn new_comment_text(label: &SharedString, cx: &mut App) -> Entity<Markdown> {
    let text = label.replace("\r\n", "\n");
    cx.new(|cx| {
        let links = comment_path_links(&text);
        Markdown::new_linked_text(text.into(), links, cx)
    })
}

fn comment_path_links(text: &str) -> Vec<Range<usize>> {
    let words = text.split_inclusive(char::is_whitespace);
    let word_positions = words.scan(0, |offset, word| {
        let start = *offset;
        *offset += word.len();
        Some((start, word.trim_end()))
    });
    word_positions
        .filter_map(|(offset, word)| parse_comment_path_link(offset, word))
        .collect()
}

fn parse_comment_path_link(offset: usize, word: &str) -> Option<Range<usize>> {
    let token = word.trim_start_matches(['`', '(', '[', '{', '<', '"', '\'']);
    let start = offset + word.len() - token.len();
    let token = token.trim_end_matches([
        '`', ')', ']', '}', '>', '"', '\'', '.', ',', ';', ':', '!', '?',
    ]);
    let (path, line) = token.rsplit_once(':')?;
    if token.contains("://") || line.parse::<u32>().ok()? == 0 {
        return None;
    }
    let position = PathWithPosition::parse_str(token);
    if position.row? == 0 || !path.chars().any(char::is_alphabetic) {
        return None;
    }
    Some(start..start + token.len())
}

pub(crate) fn render_comment_text(
    text: Entity<Markdown>,
    workspace: &Option<WeakEntity<Workspace>>,
    comment_path: &Path,
    cx: &mut BlockContext,
) -> AnyElement {
    let mut style = MarkdownStyle::themed(MarkdownFont::Editor, cx.window, cx.app);
    style.base_text_style = cx.editor_style.text.clone();
    style.base_text_style.line_height = cx.line_height.into();
    let workspace = workspace.clone();
    let comment_directory = comment_path.parent().map(Path::to_path_buf);
    div()
        .debug_selector(|| "line-comment-text".to_string())
        .block_mouse_except_scroll()
        .flex_1()
        .min_w_0()
        .font(cx.editor_style.text.font())
        .text_size(cx.editor_style.text.font_size)
        .line_height(cx.line_height)
        .child(
            MarkdownElement::new(text, style).on_url_click(move |reference, window, cx| {
                if let Some(workspace) = workspace.as_ref() {
                    open_comment_path_link(
                        workspace,
                        &reference,
                        comment_directory.as_deref(),
                        window,
                        cx,
                    );
                }
            }),
        )
        .into_any_element()
}

fn open_comment_path_link(
    workspace: &WeakEntity<Workspace>,
    reference: &str,
    comment_directory: Option<&Path>,
    window: &mut Window,
    cx: &mut App,
) {
    let location = PathWithPosition::parse_str(reference);
    let resolved = resolve_open_target(
        workspace,
        PathMatching::Exact,
        &location.path.to_string_lossy(),
        comment_directory,
        cx,
    );
    let workspace = workspace.clone();
    let task = window.spawn(cx, {
        let workspace = workspace.clone();
        async move |cx| {
            let target = resolved
                .await
                .filter(|target| target.is_file())
                .with_context(|| {
                    format!(
                        "Line comment link target does not exist: {}",
                        location.path.display()
                    )
                })?;
            let path = target.path().path.clone();
            let item = workspace
                .update_in(cx, |workspace, window, cx| {
                    let options = OpenOptions {
                        visible: Some(OpenVisible::None),
                        ..Default::default()
                    };
                    workspace.open_abs_path(path.clone(), options, window, cx)
                })
                .with_context(|| format!("Find the workspace for comment link {}", path.display()))?
                .await
                .with_context(|| format!("Open the line comment link {}", path.display()))?;
            if let Some(editor) = item.downcast::<Editor>() {
                editor
                    .update_in(cx, |editor, window, cx| {
                        if let Some(buffer) = editor.buffer().read(cx).as_singleton() {
                            let row = location.row.unwrap_or(1).saturating_sub(1);
                            let column = location.column.unwrap_or(1).saturating_sub(1);
                            let point = buffer
                                .read(cx)
                                .snapshot()
                                .point_from_external_input(row, column);
                            editor.go_to_singleton_buffer_point(point, window, cx);
                        }
                    })
                    .with_context(|| {
                        format!("Navigate to the line comment link {}", path.display())
                    })?;
            }
            anyhow::Ok(())
        }
    });
    task.detach_and_notify_err(workspace, window, cx);
}
