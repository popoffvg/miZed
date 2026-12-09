use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::Context as _;
use collections::HashMap;
use fs::{Fs, RemoveOptions};
use futures::{StreamExt as _, channel::oneshot};
use gpui::{App, AppContext as _, Context, Entity, Global, Task, TaskExt as _, WeakEntity};
use serde::{Deserialize, Serialize};
use util::ResultExt as _;
use workspace::WorkspaceId;

use crate::comment_store_path::{CommentStoreName, line_comment_store_path};

pub(crate) const STORE_VERSION: u32 = 1;
const STORE_WATCH_LATENCY: Duration = Duration::from_millis(100);

/// Comments in one named workspace store.
pub struct CommentStore {
    path: PathBuf,
    files: BTreeMap<String, Vec<LineComment>>,
    last_sequence: Option<u64>,
    state: CommentStoreState,
    saves: async_channel::Sender<CommentSave>,
    _watch: Task<()>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CommentStoreState {
    Unavailable,
    ReadOnly,
    Ready,
}

enum CommentStoreContents {
    ReadOnly(StoreFile),
    Ready(StoreFile),
}

struct CommentSave {
    store: Entity<CommentStore>,
    change: CommentChange,
    reply: oneshot::Sender<anyhow::Result<CommentSaveResult>>,
}

enum CommentChange {
    Reload,
    Edit(CommentEdit),
    Patch {
        path: String,
        line: u32,
        sequence: Option<u64>,
        text: Option<String>,
        done: Option<bool>,
    },
    Clear {
        path: Option<String>,
    },
    DeleteStoreFile,
}

#[derive(Default)]
struct CommentSaveResult {
    cleared: usize,
    edited: Option<LineComment>,
}

struct CommentEdit {
    path: String,
    line: u32,
    previous: Option<LineComment>,
    replacement: Option<LineComment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineComment {
    /// 1-based line that the comment starts on.
    pub line: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence: Option<u64>,
    /// Optional 1-based last line of the comment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u32>,
    pub text: String,
    /// Always written, so readers can match open comments with `done == false`.
    #[serde(default)]
    pub done: bool,
    #[serde(default)]
    pub orphaned: bool,
    #[serde(default)]
    pub author: Author,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Author {
    #[default]
    Human,
    Agent,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum CommentStatus {
    Open,
    Done,
}

impl From<bool> for CommentStatus {
    fn from(done: bool) -> Self {
        if done { Self::Done } else { Self::Open }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoreFile {
    version: u32,
    #[serde(default)]
    last_sequence: Option<u64>,
    files: BTreeMap<String, Vec<LineComment>>,
}

impl StoreFile {
    fn next_comment_sequence(last_sequence: Option<u64>) -> anyhow::Result<u64> {
        let last_sequence = last_sequence.unwrap_or_default();
        last_sequence
            .checked_add(1)
            .with_context(|| format!("Allocate a line comment sequence after {last_sequence}"))
    }

    fn validate_comment_sequences(&self) -> anyhow::Result<Option<u64>> {
        let mut last_sequence = self.last_sequence;
        for (path, comments) in &self.files {
            let mut sequences = BTreeSet::new();
            for comment in comments {
                let Some(sequence) = comment.sequence else {
                    continue;
                };
                anyhow::ensure!(
                    sequence > 0,
                    "Invalid line comment sequence zero at {path}:{}",
                    comment.line
                );
                let distinct = sequences.insert((comment.line, sequence));
                anyhow::ensure!(
                    distinct,
                    "Duplicate line comment sequence {sequence} at {path}:{}",
                    comment.line
                );
                last_sequence = last_sequence.max(Some(sequence));
            }
        }
        Ok(last_sequence)
    }

    fn assign_comment_sequences(&mut self) -> anyhow::Result<()> {
        for comments in self.files.values_mut() {
            for comment in comments.iter_mut().rev() {
                if comment.sequence.is_some() {
                    continue;
                }
                let sequence = Self::next_comment_sequence(self.last_sequence)?;
                self.last_sequence = Some(sequence);
                comment.sequence = Some(sequence);
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct CommentStores(HashMap<(WorkspaceId, CommentStoreName), WeakEntity<CommentStore>>);

impl Global for CommentStores {}

impl LineComment {
    pub(crate) fn comment_sequence(&self) -> u64 {
        self.sequence.unwrap_or_default()
    }

    pub fn last_line(&self) -> u32 {
        self.end_line.unwrap_or(self.line).max(self.line)
    }
}

impl CommentStore {
    /// Editors that select the same workspace and name share one store and watch.
    pub fn open_workspace_comment_store(
        workspace_id: WorkspaceId,
        name: CommentStoreName,
        fs: Arc<dyn Fs>,
        cx: &mut App,
    ) -> Entity<CommentStore> {
        let key = (workspace_id, name);
        if let Some(store) = cx
            .default_global::<CommentStores>()
            .0
            .get(&key)
            .and_then(WeakEntity::upgrade)
        {
            return store;
        }
        let path = line_comment_store_path(workspace_id.into(), &key.1);
        let (saves, pending_saves) = async_channel::unbounded();
        let save_path = path.clone();
        let save_fs = fs.clone();
        cx.spawn(async move |cx| {
            let mut recreate_folder = false;
            while let Ok(CommentSave {
                store,
                change,
                reply,
            }) = pending_saves.recv().await
            {
                let path = save_path.clone();
                let fs = save_fs.clone();
                let last_sequence = store.read_with(cx, |store, _| store.last_sequence);
                let (result, store_file) = cx
                    .background_spawn(async move {
                        save_and_reload_comments(
                            fs.as_ref(),
                            &path,
                            change,
                            recreate_folder,
                            last_sequence,
                        )
                        .await
                    })
                    .await;
                recreate_folder = result.is_err();
                store.update(cx, |store, cx| {
                    store.apply_store_contents(store_file);
                    cx.notify();
                });
                reply.send(result).ok();
            }
        })
        .detach();
        let store = cx.new(|cx| CommentStore {
            path: path.clone(),
            files: BTreeMap::new(),
            last_sequence: None,
            state: CommentStoreState::Unavailable,
            saves,
            _watch: cx.spawn(async move |store, cx| {
                watch_and_reload_comment_store(store, path, fs, cx).await
            }),
        });
        Self::register_comment_store(&store, key, cx);
        store
    }

    fn register_comment_store(
        store: &Entity<Self>,
        key: (WorkspaceId, CommentStoreName),
        cx: &mut App,
    ) {
        cx.default_global::<CommentStores>()
            .0
            .insert(key.clone(), store.downgrade());
        let store_id = store.entity_id();
        cx.observe_release(store, move |_, cx| {
            let stores = &mut cx.default_global::<CommentStores>().0;
            let same_store = stores
                .get(&key)
                .is_some_and(|store| store.entity_id() == store_id);
            if !same_store {
                return;
            }
            stores.remove(&key);
        })
        .detach();
    }

    /// The comments stored for a file path.
    pub fn comments(&self, path: &str) -> &[LineComment] {
        self.files.get(path).map(Vec::as_slice).unwrap_or_default()
    }

    pub fn latest_comment(&self, path: &str, line: u32) -> Option<&LineComment> {
        let comments = self.comments(path);
        comments.get(latest_comment_index(comments, line)?)
    }

    pub fn all_comments(&self) -> impl Iterator<Item = (&str, &LineComment)> {
        self.files.iter().flat_map(|(path, comments)| {
            comments.iter().map(move |comment| (path.as_str(), comment))
        })
    }

    pub fn is_loaded(&self) -> bool {
        self.state != CommentStoreState::Unavailable
    }

    pub fn add_comment(
        &mut self,
        path: &str,
        comment: LineComment,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<LineComment>> {
        let line = comment.line;
        let save = self.save_comment_change(path, line, None, Some(comment), cx);
        let path = path.to_owned();
        cx.spawn(async move |_, _| {
            save.await?
                .with_context(|| format!("Read the saved line comment at {path}:{line}"))
        })
    }

    /// Replace the comment that starts on the same line, or add it, and save the store.
    pub fn upsert(
        &mut self,
        path: &str,
        comment: LineComment,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<()>> {
        let line = comment.line;
        let previous = self.latest_comment(path, line).cloned();
        let save = self.save_comment_change(path, line, previous, Some(comment), cx);
        cx.spawn(async move |_, _| save.await.map(drop))
    }

    pub(crate) fn set_comment_status(
        &mut self,
        path: &str,
        line: u32,
        sequence: Option<u64>,
        status: CommentStatus,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<()>> {
        let done = status == CommentStatus::Done;
        let save = self.patch_comment(path, line, sequence, None, Some(done), cx);
        cx.spawn(async move |_, _| save.await.map(drop))
    }

    pub fn edit_comment(
        &mut self,
        path: &str,
        line: u32,
        text: Option<String>,
        done: Option<bool>,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<LineComment>> {
        self.patch_comment(path, line, None, text, done, cx)
    }

    fn patch_comment(
        &mut self,
        path: &str,
        line: u32,
        sequence: Option<u64>,
        text: Option<String>,
        done: Option<bool>,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<LineComment>> {
        if !Path::new(path).is_absolute() {
            return Task::ready(Err(anyhow::anyhow!(
                "Edit line comments with an absolute file path"
            )));
        }
        self.save(
            CommentChange::Patch {
                path: path.to_owned(),
                line,
                sequence,
                text,
                done,
            },
            |result| result.edited.context("The line comment edit has no result"),
            cx,
        )
    }

    /// Remove the comment that starts on this line, and save the store.
    pub fn remove(
        &mut self,
        path: &str,
        line: u32,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<()>> {
        let previous = self.latest_comment(path, line).cloned();
        let save = self.save_comment_change(path, line, previous, None, cx);
        cx.spawn(async move |_, _| save.await.map(drop))
    }

    /// Clear comments in one file or in the entire store.
    pub fn clear_comments(
        &mut self,
        path: Option<&str>,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<usize>> {
        if path.is_some_and(|path| !Path::new(path).is_absolute()) {
            return Task::ready(Err(anyhow::anyhow!(
                "Clear line comments with an absolute file path"
            )));
        }
        self.save(
            CommentChange::Clear {
                path: path.map(str::to_owned),
            },
            |result| Ok(result.cleared),
            cx,
        )
    }

    /// Runs in the save queue, so a save sent before it cannot write the file again.
    pub fn delete_store_file(&mut self, cx: &mut Context<Self>) -> Task<anyhow::Result<()>> {
        self.save(CommentChange::DeleteStoreFile, |_| Ok(()), cx)
    }

    pub(crate) fn save_comment_change(
        &mut self,
        path: &str,
        line: u32,
        previous: Option<LineComment>,
        replacement: Option<LineComment>,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<Option<LineComment>>> {
        if !Path::new(path).is_absolute() {
            return Task::ready(Err(anyhow::anyhow!(
                "Save line comments with an absolute file path"
            )));
        }
        self.save(
            CommentChange::Edit(CommentEdit {
                path: path.to_owned(),
                line,
                previous,
                replacement,
            }),
            |result| Ok(result.edited),
            cx,
        )
    }

    fn reload_comments(&mut self, cx: &mut Context<Self>) -> Task<anyhow::Result<()>> {
        self.save(CommentChange::Reload, |_| Ok(()), cx)
    }

    fn save<T: 'static>(
        &mut self,
        change: CommentChange,
        output: impl FnOnce(CommentSaveResult) -> anyhow::Result<T> + 'static,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<T>> {
        if self.state == CommentStoreState::ReadOnly && !matches!(change, CommentChange::Reload) {
            self.reload_comments(cx).detach_and_log_err(cx);
            let path = self.path.display();
            return Task::ready(Err(anyhow::anyhow!(
                "Save comment IDs in {path} before you edit its comments"
            )));
        }
        let (reply, result) = oneshot::channel();
        if self
            .saves
            .try_send(CommentSave {
                store: cx.entity(),
                change,
                reply,
            })
            .is_err()
        {
            return Task::ready(Err(anyhow::anyhow!(
                "The line comment save queue is closed"
            )));
        }
        cx.spawn(async move |_, _| {
            let result = result
                .await
                .context("The line comment save did not complete")??;
            output(result)
        })
    }

    fn apply_store_contents(&mut self, contents: Option<CommentStoreContents>) {
        let (store, state) = match contents {
            Some(CommentStoreContents::Ready(store)) => (store, CommentStoreState::Ready),
            Some(CommentStoreContents::ReadOnly(store)) => (store, CommentStoreState::ReadOnly),
            None => {
                self.state = CommentStoreState::Unavailable;
                return;
            }
        };
        self.state = state;
        self.last_sequence = self.last_sequence.max(store.last_sequence);
        self.files = store.files;
    }
}

async fn save_and_reload_comments(
    fs: &dyn Fs,
    path: &Path,
    change: CommentChange,
    recreate_folder: bool,
    last_sequence: Option<u64>,
) -> (
    anyhow::Result<CommentSaveResult>,
    Option<CommentStoreContents>,
) {
    let reload = matches!(change, CommentChange::Reload);
    let error = match write_comment_change(fs, path, change, recreate_folder, last_sequence).await {
        Ok((store, result)) => return (Ok(result), Some(CommentStoreContents::Ready(store))),
        Err(error) => error,
    };
    if !reload {
        let recovered =
            write_comment_change(fs, path, CommentChange::Reload, false, last_sequence).await;
        if let Some((store, _)) = recovered.log_err() {
            return (Err(error), Some(CommentStoreContents::Ready(store)));
        }
    }
    let contents = load_store(fs, path)
        .await
        .log_err()
        .map(CommentStoreContents::ReadOnly);
    (Err(error), contents)
}

async fn write_comment_change(
    fs: &dyn Fs,
    path: &Path,
    change: CommentChange,
    recreate_folder: bool,
    last_sequence: Option<u64>,
) -> anyhow::Result<(StoreFile, CommentSaveResult)> {
    if recreate_folder && let Some(folder) = path.parent() {
        fs.create_dir(folder).await.with_context(|| {
            format!("Create the line comment store folder {}", folder.display())
        })?;
    }
    let previous_store = load_store(fs, path).await?;
    let mut store = previous_store.clone();
    store.last_sequence = store.last_sequence.max(last_sequence);
    store
        .assign_comment_sequences()
        .with_context(|| format!("Assign line comment sequences in {}", path.display()))?;
    let mut result = CommentSaveResult::default();
    match change {
        CommentChange::Reload => {}
        CommentChange::Edit(edit) => {
            result.edited = apply_comment_edit(&mut store, edit)?;
        }
        CommentChange::Patch {
            path,
            line,
            sequence,
            text,
            done,
        } => {
            let comments = store
                .files
                .get_mut(&path)
                .with_context(|| format!("Find the line comment file for {path}:{line}"))?;
            let index = match sequence {
                Some(sequence) => comments.iter().position(|comment| {
                    comment.line == line && comment.comment_sequence() == sequence
                }),
                None => latest_comment_index(comments, line),
            }
            .with_context(|| format!("Find the line comment to edit at {path}:{line}"))?;
            if done == Some(false) {
                anyhow::ensure!(
                    !comments
                        .iter()
                        .enumerate()
                        .any(|(other, comment)| other != index
                            && comment.line == line
                            && !comment.done),
                    "Complete the open comment at {path}:{line} before you reopen another"
                );
            }
            let comment = &mut comments[index];
            if let Some(text) = text {
                comment.text = text;
            }
            if let Some(done) = done {
                comment.done = done;
            }
            result.edited = Some(comment.clone());
        }
        CommentChange::Clear { path } => {
            result.cleared = if let Some(path) = path {
                store
                    .files
                    .remove(&path)
                    .map_or(0, |comments| comments.len())
            } else {
                let cleared = store.files.values().map(Vec::len).sum();
                store.files.clear();
                cleared
            };
        }
        CommentChange::DeleteStoreFile => {
            let options = RemoveOptions {
                recursive: false,
                ignore_if_not_exists: true,
            };
            fs.remove_file(path, options)
                .await
                .with_context(|| format!("Delete the line comment store {}", path.display()))?;
            store.files.clear();
            return Ok((store, result));
        }
    }
    if store.files == previous_store.files {
        return Ok((store, result));
    }
    let text = serde_json::to_string_pretty(&store)
        .with_context(|| format!("Encode the line comment store {}", path.display()))?;
    anyhow::ensure!(
        load_store(fs, path).await? == previous_store,
        "The line comment store {} changed during the save",
        path.display()
    );
    fs.atomic_write(path.to_path_buf(), text)
        .await
        .with_context(|| format!("Save the line comment store {}", path.display()))?;
    Ok((store, result))
}

fn apply_comment_edit(
    store: &mut StoreFile,
    change: CommentEdit,
) -> anyhow::Result<Option<LineComment>> {
    if let Some(previous) = change.previous {
        let comments = store
            .files
            .get_mut(&change.path)
            .with_context(|| format!("Find the edited line comment file {}", change.path))?;
        let index = comments
            .iter()
            .position(|comment| *comment == previous)
            .with_context(|| {
                format!(
                    "The line comment at {}:{} changed before the save",
                    change.path, change.line
                )
            })?;
        if let Some(mut replacement) = change.replacement {
            replacement.sequence = previous.sequence;
            comments[index] = replacement.clone();
            return Ok(Some(replacement));
        }
        comments.remove(index);
        if comments.is_empty() {
            store.files.remove(&change.path);
        }
        return Ok(None);
    }

    let Some(mut replacement) = change.replacement else {
        return Ok(None);
    };
    let comments = store.files.entry(change.path.clone()).or_default();
    anyhow::ensure!(
        !comments
            .iter()
            .any(|comment| comment.line == change.line && !comment.done),
        "An open comment already starts at {}:{}",
        change.path,
        change.line
    );
    let sequence = StoreFile::next_comment_sequence(store.last_sequence)?;
    store.last_sequence = Some(sequence);
    replacement.sequence = Some(sequence);
    comments.insert(0, replacement.clone());
    comments.sort_by_key(|comment| comment.line);
    Ok(Some(replacement))
}

async fn watch_and_reload_comment_store(
    store: WeakEntity<CommentStore>,
    path: PathBuf,
    fs: Arc<dyn Fs>,
    cx: &mut gpui::AsyncApp,
) {
    let Some(folder) = path.parent() else {
        return;
    };
    'watch: loop {
        fs.create_dir(folder).await.log_err();
        let (mut events, _watcher) = fs.watch(folder, STORE_WATCH_LATENCY).await;
        loop {
            let Ok(reload) = store.update(cx, |store, cx| store.reload_comments(cx)) else {
                return;
            };
            reload.await.log_err();
            loop {
                let Some(events) = events.next().await else {
                    return;
                };
                if events.iter().any(|event| event.path == folder) {
                    continue 'watch;
                }
                if events.iter().any(|event| event.path == path) {
                    break;
                }
            }
        }
    }
}

async fn load_store(fs: &dyn Fs, path: &Path) -> anyhow::Result<StoreFile> {
    let text = match fs.load(path).await {
        Ok(text) => text,
        Err(error) => {
            let metadata = fs.metadata(path).await.with_context(|| {
                format!(
                    "Read the line comment store metadata for {}",
                    path.display()
                )
            })?;
            if metadata.is_some() {
                return Err(error)
                    .with_context(|| format!("Load the line comment store {}", path.display()));
            }
            String::new()
        }
    };
    if text.trim().is_empty() {
        return Ok(StoreFile {
            version: STORE_VERSION,
            last_sequence: None,
            files: BTreeMap::new(),
        });
    }
    let mut store: StoreFile = serde_json::from_str(&text)
        .with_context(|| format!("Could not read the line comments in {}", path.display()))?;
    anyhow::ensure!(
        store.version == STORE_VERSION,
        "The line comment store {} has version {}, and miZed reads version {STORE_VERSION}",
        path.display(),
        store.version
    );
    store.last_sequence = store
        .validate_comment_sequences()
        .with_context(|| format!("Validate line comment sequences in {}", path.display()))?;
    Ok(store)
}

fn latest_comment_index(comments: &[LineComment], line: u32) -> Option<usize> {
    let indexed_comments = comments.iter().enumerate().rev();
    let line_comments = indexed_comments.filter(|(_, comment)| comment.line == line);
    let latest = line_comments.max_by_key(|(_, comment)| comment.comment_sequence());
    latest.map(|(index, _)| index)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use util::path;

    #[cfg(unix)]
    #[gpui::test]
    async fn legacy_comments_stay_readable_when_the_store_cannot_save_ids(
        cx: &gpui::TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt;
        use util::test::TempTree;

        let legacy = json!({
            "version": STORE_VERSION,
            "files": { "/main.rs": [{ "line": 1, "text": "Readable" }] }
        });
        let tree = TempTree::new(json!({ "store.json": legacy.to_string() }));
        let path = tree.path().join("store.json");
        let fs = fs::RealFs::new(None, cx.executor());
        cx.executor().allow_parking();
        let permissions = std::fs::metadata(tree.path()).unwrap().permissions();
        std::fs::set_permissions(tree.path(), std::fs::Permissions::from_mode(0o500)).unwrap();

        let (result, contents) =
            save_and_reload_comments(fs.as_ref(), &path, CommentChange::Reload, false, None).await;

        std::fs::set_permissions(tree.path(), permissions).unwrap();
        assert!(result.is_err());
        let Some(CommentStoreContents::ReadOnly(store)) = contents else {
            panic!("The legacy comment store should remain readable");
        };
        assert_eq!(store.files["/main.rs"][0].text, "Readable");
        assert!(store.files["/main.rs"][0].sequence.is_none());
    }

    #[gpui::test]
    async fn a_stale_comment_button_cannot_reopen_the_surviving_comment(
        cx: &mut gpui::TestAppContext,
    ) {
        let fs = fs::FakeFs::new(cx.executor());
        let workspace_id = WorkspaceId::from_i64(1);
        let name = CommentStoreName::default();
        let path = line_comment_store_path(workspace_id.into(), &name);
        let file = path!("/main.rs");
        let legacy = json!({
            "version": STORE_VERSION,
            "files": { file: [
                { "line": 1, "text": "Removed", "done": true },
                { "line": 1, "text": "Survives", "done": true }
            ] }
        });
        fs.create_dir(path.parent().unwrap()).await.unwrap();
        fs.insert_file(&path, legacy.to_string().into_bytes()).await;
        let store = cx.update(|cx| {
            CommentStore::open_workspace_comment_store(workspace_id, name, fs.clone(), cx)
        });
        cx.run_until_parked();
        let stale_sequence =
            store.read_with(cx, |store, _| store.comments(file)[0].comment_sequence());
        let mut on_disk: serde_json::Value =
            serde_json::from_str(&fs.load(&path).await.unwrap()).unwrap();
        on_disk["files"][file].as_array_mut().unwrap().remove(0);
        fs.pause_events();
        fs.atomic_write(path.clone(), on_disk.to_string())
            .await
            .unwrap();

        let reopen = store.update(cx, |store, cx| {
            store.set_comment_status(file, 1, Some(stale_sequence), CommentStatus::Open, cx)
        });

        assert!(reopen.await.is_err());
        let saved = load_store(fs.as_ref(), &path).await.unwrap();
        assert_eq!(saved.files[file][0].text, "Survives");
        assert!(saved.files[file][0].done);

        let surviving_sequence = saved.files[file][0].sequence.unwrap();
        store
            .update(cx, |store, cx| {
                store.set_comment_status(file, 1, Some(surviving_sequence), CommentStatus::Open, cx)
            })
            .await
            .unwrap();
        fs.unpause_events_and_flush();
    }

    #[gpui::test]
    async fn appending_legacy_comments_keeps_existing_sequences(cx: &gpui::TestAppContext) {
        let fs = fs::FakeFs::new(cx.executor());
        let path = Path::new(path!("/store.json"));
        let file = path!("/main.rs");
        let stored = json!({
            "version": STORE_VERSION,
            "files": { file: [
                { "line": 1, "text": "First" },
                { "line": 1, "text": "Second", "done": true }
            ] }
        });
        fs.insert_file(path, stored.to_string().into_bytes()).await;
        let (original, _) =
            write_comment_change(fs.as_ref(), path, CommentChange::Reload, false, None)
                .await
                .unwrap();

        let mut stored = serde_json::to_value(&original).unwrap();
        stored["files"][file]
            .as_array_mut()
            .unwrap()
            .push(json!({ "line": 1, "text": "Third", "done": true }));
        fs.atomic_write(path.to_path_buf(), stored.to_string())
            .await
            .unwrap();
        let (store, _) = write_comment_change(
            fs.as_ref(),
            path,
            CommentChange::Reload,
            false,
            original.last_sequence,
        )
        .await
        .unwrap();

        assert_eq!(&store.files[file][..2], &original.files[file]);
        assert_eq!(store.files[file][2].sequence, Some(3));
        assert!(load_store(fs.as_ref(), path).await.unwrap() == store);
    }

    #[gpui::test]
    async fn patch_edits_the_latest_comment_in_any_file_order(cx: &gpui::TestAppContext) {
        let fs = fs::FakeFs::new(cx.executor());
        let path = Path::new(path!("/store.json"));
        let file = path!("/main.rs");
        let stored = json!({
            "version": STORE_VERSION,
            "files": { file: [
                { "line": 1, "sequence": 5, "text": "First", "done": true },
                { "line": 1, "sequence": 6, "text": "Second" }
            ] }
        });
        fs.insert_file(path, stored.to_string().into_bytes()).await;

        let (store, _) = write_comment_change(
            fs.as_ref(),
            path,
            CommentChange::Patch {
                path: file.to_owned(),
                line: 1,
                sequence: None,
                text: Some("Edited".to_owned()),
                done: None,
            },
            false,
            None,
        )
        .await
        .unwrap();

        assert_eq!(store.files[file][0].text, "First");
        assert_eq!(store.files[file][1].text, "Edited");
    }

    #[gpui::test]
    async fn cleared_comments_keep_their_sequences_reserved(cx: &gpui::TestAppContext) {
        let fs = fs::FakeFs::new(cx.executor());
        let path = Path::new(path!("/store.json"));
        let file = path!("/main.rs");
        let stored = json!({
            "version": STORE_VERSION,
            "files": { file: [{ "line": 1, "sequence": 5, "text": "Old comment" }] }
        });
        fs.insert_file(path, stored.to_string().into_bytes()).await;
        write_comment_change(
            fs.as_ref(),
            path,
            CommentChange::Clear { path: None },
            false,
            None,
        )
        .await
        .unwrap();
        let replacement = LineComment {
            line: 1,
            sequence: None,
            end_line: None,
            text: "New comment".to_owned(),
            done: false,
            orphaned: false,
            author: Author::Human,
        };

        let (_, result) = write_comment_change(
            fs.as_ref(),
            path,
            CommentChange::Edit(CommentEdit {
                path: file.to_owned(),
                line: 1,
                previous: None,
                replacement: Some(replacement),
            }),
            false,
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.edited.unwrap().sequence, Some(6));
    }

    #[gpui::test]
    async fn a_deleted_store_file_keeps_live_comment_sequences_reserved(
        cx: &mut gpui::TestAppContext,
    ) {
        let fs = fs::FakeFs::new(cx.executor());
        let workspace_id = WorkspaceId::from_i64(1);
        let name = CommentStoreName::default();
        let path = line_comment_store_path(workspace_id.into(), &name);
        let file = path!("/main.rs");
        let stored = json!({
            "version": STORE_VERSION,
            "files": { file: [{ "line": 1, "sequence": 5, "text": "Old comment" }] }
        });
        fs.create_dir(path.parent().unwrap()).await.unwrap();
        fs.insert_file(&path, stored.to_string().into_bytes()).await;
        let store = cx.update(|cx| {
            CommentStore::open_workspace_comment_store(workspace_id, name, fs.clone(), cx)
        });
        cx.run_until_parked();
        fs.remove_file(&path, fs::RemoveOptions::default())
            .await
            .unwrap();
        cx.run_until_parked();

        let replacement = store.update(cx, |store, cx| {
            store.add_comment(
                file,
                LineComment {
                    line: 1,
                    sequence: None,
                    end_line: None,
                    text: "New comment".to_owned(),
                    done: false,
                    orphaned: false,
                    author: Author::Human,
                },
                cx,
            )
        });

        assert_eq!(replacement.await.unwrap().sequence, Some(6));
    }

    #[gpui::test]
    fn release_removes_only_the_matching_comment_store(cx: &mut gpui::TestAppContext) {
        let fs = fs::FakeFs::new(cx.executor());
        let open = |cx: &mut App| {
            CommentStore::open_workspace_comment_store(
                WorkspaceId::from_i64(1),
                CommentStoreName::default(),
                fs.clone(),
                cx,
            )
        };
        let original = cx.update(open);
        let replacement = cx.update(|cx| {
            let original_id = original.entity_id();
            drop(original);
            let replacement = open(cx);
            assert_ne!(original_id, replacement.entity_id());
            replacement
        });
        cx.update(|cx| {
            assert_eq!(open(cx).entity_id(), replacement.entity_id());
            drop(replacement);
        });
        cx.update(|cx| assert!(cx.global::<CommentStores>().0.is_empty()));
    }
}
