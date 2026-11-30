use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use fs::{Fs, PathEvent, PathEventKind};
use futures::{StreamExt as _, TryStreamExt as _};
use gpui::{AsyncApp, Context, Entity, Subscription, Task, WeakEntity};
use util::ResultExt as _;
use workspace::WorkspaceId;

use crate::{
    CommentStore, CommentStoreName,
    comment_store_path::{named_comment_store, named_comment_store_folder},
};

#[derive(Default)]
pub(crate) struct WorkspaceCommentOptions {
    workspace_id: Option<WorkspaceId>,
    fs: Option<Arc<dyn Fs>>,
    stores: BTreeMap<CommentStoreName, (Entity<CommentStore>, Subscription)>,
    discovered_stores: BTreeSet<CommentStoreName>,
    discovery: Option<Task<()>>,
    write_store: CommentStoreName,
    pub(crate) visible_stores: Option<BTreeSet<CommentStoreName>>,
    pub(crate) hide_done_in_editor: bool,
}

impl WorkspaceCommentOptions {
    pub(crate) fn connect(
        &mut self,
        workspace_id: WorkspaceId,
        fs: Arc<dyn Fs>,
        cx: &mut Context<Self>,
    ) {
        if self.workspace_id == Some(workspace_id) {
            return;
        }
        self.workspace_id = Some(workspace_id);
        self.fs = Some(fs.clone());
        self.stores.clear();
        self.discovered_stores.clear();
        self.register_comment_store(self.write_store.clone(), cx);
        self.register_comment_store(CommentStoreName::default(), cx);
        let folder = named_comment_store_folder(workspace_id.into());
        self.discovery = Some(cx.spawn(async move |options, cx| {
            watch_named_comment_stores(options, fs, folder, cx).await;
        }));
        cx.notify();
    }

    fn discovery_changed(&self, folder: &Path, events: &[PathEvent]) -> bool {
        events.iter().any(|event| {
            event.kind == Some(PathEventKind::Rescan)
                || event.path.parent() == Some(folder)
                    && named_comment_store(&event.path).is_some_and(|name| {
                        event.kind == Some(PathEventKind::Removed)
                            || !self.discovered_stores.contains(&name)
                    })
        })
    }

    fn set_discovered_stores(&mut self, names: BTreeSet<CommentStoreName>, cx: &mut Context<Self>) {
        if self.discovered_stores == names {
            return;
        }
        for name in &names {
            self.register_comment_store(name.clone(), cx);
        }
        self.discovered_stores = names;
        let default = CommentStoreName::default();
        self.stores.retain(|name, _| {
            *name == default || *name == self.write_store || self.discovered_stores.contains(name)
        });
        cx.notify();
    }

    fn register_comment_store(&mut self, name: CommentStoreName, cx: &mut Context<Self>) {
        let (Some(workspace_id), Some(fs)) = (self.workspace_id, self.fs.as_ref()) else {
            return;
        };
        self.stores.entry(name.clone()).or_insert_with(|| {
            let store = CommentStore::workspace_comment_store(workspace_id, name, fs.clone(), cx);
            let subscription = cx.observe(&store, |_, _, cx| cx.notify());
            (store, subscription)
        });
    }

    pub(crate) fn set_write_store(&mut self, name: CommentStoreName, cx: &mut Context<Self>) {
        if self.write_store == name {
            return;
        }
        let previous = std::mem::replace(&mut self.write_store, name.clone());
        if previous != CommentStoreName::default() && !self.discovered_stores.contains(&previous) {
            self.stores.remove(&previous);
        }
        self.register_comment_store(name, cx);
        cx.notify();
    }

    pub(crate) fn write_store_name(&self) -> &CommentStoreName {
        &self.write_store
    }

    pub(crate) fn select_visible_store(
        &mut self,
        name: Option<&CommentStoreName>,
        cx: &mut Context<Self>,
    ) {
        if let Some(name) = name {
            let names = self.visible_stores.get_or_insert_default();
            if !names.remove(name) {
                names.insert(name.clone());
            }
        } else {
            self.visible_stores = None;
        }
        cx.notify();
    }

    pub(crate) fn store_names(&self) -> impl Iterator<Item = &CommentStoreName> {
        self.stores.keys()
    }

    pub(crate) fn comment_store(&self, name: &CommentStoreName) -> Option<&Entity<CommentStore>> {
        self.stores.get(name).map(|(store, _)| store)
    }

    pub(crate) fn visible_comment_stores(
        &self,
    ) -> impl Iterator<Item = (&CommentStoreName, &Entity<CommentStore>)> {
        self.stores.iter().filter_map(|(name, (store, _))| {
            self.visible_stores
                .as_ref()
                .is_none_or(|names| names.contains(name))
                .then_some((name, store))
        })
    }
}

async fn watch_named_comment_stores(
    options: WeakEntity<WorkspaceCommentOptions>,
    fs: Arc<dyn Fs>,
    folder: PathBuf,
    cx: &mut AsyncApp,
) {
    'watch: loop {
        if fs.create_dir(&folder).await.log_err().is_none() {
            return;
        }
        let (mut changes, _watcher) = fs.watch(&folder, Duration::from_millis(100)).await;
        if reload_named_comment_stores(&options, fs.as_ref(), &folder, cx)
            .await
            .is_err()
        {
            return;
        }
        while let Some(events) = changes.next().await {
            if events.iter().any(|event| event.path == folder) && !fs.is_dir(&folder).await {
                continue 'watch;
            }
            let Ok(changed) =
                options.read_with(cx, |options, _| options.discovery_changed(&folder, &events))
            else {
                return;
            };
            if changed
                && reload_named_comment_stores(&options, fs.as_ref(), &folder, cx)
                    .await
                    .is_err()
            {
                return;
            }
        }
        return;
    }
}

async fn reload_named_comment_stores(
    options: &WeakEntity<WorkspaceCommentOptions>,
    fs: &dyn Fs,
    folder: &Path,
    cx: &mut AsyncApp,
) -> anyhow::Result<()> {
    if let Some(names) = list_named_comment_stores(fs, folder).await.log_err() {
        options.update(cx, |options, cx| options.set_discovered_stores(names, cx))?;
    }
    Ok(())
}

async fn list_named_comment_stores(
    fs: &dyn Fs,
    folder: &Path,
) -> anyhow::Result<BTreeSet<CommentStoreName>> {
    let mut entries = fs.read_dir(folder).await?;
    let mut names = BTreeSet::new();
    while let Some(path) = entries.try_next().await? {
        if let Some(name) = named_comment_store(&path)
            && fs.is_file(&path).await
        {
            names.insert(name);
        }
    }
    Ok(names)
}
