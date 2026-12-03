//! The library and the `mized-mcp` binary both compile this file, so they agree on the default address.

use std::path::PathBuf;

use anyhow::{Context as _, Result};

pub(crate) fn default_mcp_address_file() -> Result<PathBuf> {
    Ok(std::env::home_dir()
        .context("Could not find the home folder for the miZed MCP address")?
        .join(".mized-mcp-address"))
}
