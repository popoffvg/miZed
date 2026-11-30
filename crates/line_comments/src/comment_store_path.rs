use std::{
    fmt,
    path::{Path, PathBuf},
    str::FromStr,
};

const DEFAULT_COMMENT_STORE: &str = "default";
const MAX_STORE_NAME_LENGTH: usize = 64;

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct CommentStoreName(String);

impl Default for CommentStoreName {
    fn default() -> Self {
        Self(DEFAULT_COMMENT_STORE.into())
    }
}

impl fmt::Display for CommentStoreName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl FromStr for CommentStoreName {
    type Err = anyhow::Error;

    fn from_str(name: &str) -> anyhow::Result<Self> {
        let name = name.trim();
        anyhow::ensure!(
            (1..=MAX_STORE_NAME_LENGTH).contains(&name.len())
                && name.bytes().all(|byte| {
                    byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'
                }),
            "Use 1 to {MAX_STORE_NAME_LENGTH} lowercase letters, digits, or hyphens for a comment store name"
        );
        Ok(Self(name.into()))
    }
}

const NAMED_STORE_PREFIX: &str = "store-";
const STORE_SUFFIX: &str = ".json";

pub(crate) fn named_comment_store_folder(workspace_id: i64) -> PathBuf {
    paths::data_dir()
        .join("line_comments")
        .join(workspace_id.to_string())
}

pub(crate) fn named_comment_store(path: &Path) -> Option<CommentStoreName> {
    let filename = path.file_name()?.to_str()?;
    let name = filename
        .strip_prefix(NAMED_STORE_PREFIX)?
        .strip_suffix(STORE_SUFFIX)?;
    let store: CommentStoreName = name.parse().ok()?;
    (store.0 == name && name != DEFAULT_COMMENT_STORE).then_some(store)
}

pub(crate) fn line_comment_store_path(workspace_id: i64, name: &CommentStoreName) -> PathBuf {
    if name.0 == DEFAULT_COMMENT_STORE {
        paths::data_dir()
            .join("line_comments")
            .join(format!("{workspace_id}{STORE_SUFFIX}"))
    } else {
        named_comment_store_folder(workspace_id)
            .join(format!("{NAMED_STORE_PREFIX}{name}{STORE_SUFFIX}"))
    }
}
