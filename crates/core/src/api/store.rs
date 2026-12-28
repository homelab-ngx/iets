//! What a store knows about the paths it holds: what built one, and what
//! it needs.

use std::collections::BTreeSet;

use crate::error::{Error, Result};
use crate::remote::grpc::drvwire::PathInfo;
use crate::remote::worker::{Connection, Transport};
pub use crate::store::path::StorePath;

/// A connection to a Nix daemon. The paths it answers about cannot be
/// garbage-collected until it is dropped.
pub struct Store(Connection);

impl Store {
    /// `url` is `daemon`, `unix:///path` or `ssh-ng://[user@]host`.
    pub fn open(url: &str) -> Result<Store> {
        let Some(t) = Transport::parse(url) else {
            return Err(Error::Usage(format!(
                "unsupported store '{url}': expected daemon, unix:///path or ssh-ng://[user@]host"
            )));
        };
        Ok(Store(Connection::open(&t, &mut |_| {})?))
    }

    /// The derivation the store recorded as the one that made `path`. It
    /// need not be in the store itself.
    pub fn deriver(&mut self, path: &StorePath) -> Result<Option<StorePath>> {
        let deriver = self.info(path)?.deriver;
        if deriver.is_empty() {
            return Ok(None);
        }
        Ok(Some(StorePath::parse(&deriver)?))
    }

    /// `roots` and everything they refer to, directly or not. With
    /// `include_outputs`, also the outputs in the store of each derivation
    /// found, and what those refer to (misc.cc:computeFSClosure).
    pub fn requisites(
        &mut self,
        roots: impl IntoIterator<Item = StorePath>,
        include_outputs: bool,
    ) -> Result<BTreeSet<StorePath>> {
        let mut seen = BTreeSet::new();
        let mut todo: Vec<StorePath> = roots.into_iter().collect();
        loop {
            let mut outputs = Vec::new();
            while let Some(path) = todo.pop() {
                if seen.contains(&path) {
                    continue;
                }
                todo.extend(parse(self.info(&path)?.references)?);
                if include_outputs && path.is_derivation() {
                    let map =
                        (self.0).query_derivation_output_map(&path.to_string(), &mut |_| {})?;
                    outputs.extend(map.into_values().flatten());
                }
                seen.insert(path);
            }
            if outputs.is_empty() {
                return Ok(seen);
            }
            // the others were never built, or were garbage-collected
            todo = parse(self.0.query_valid_paths(&outputs, &mut |_| {})?)?;
        }
    }

    fn info(&mut self, path: &StorePath) -> Result<PathInfo> {
        (self.0.query_path_info(&path.to_string(), &mut |_| {})?)
            .ok_or_else(|| Error::Store(format!("'{path}' is not in the store")))
    }
}

fn parse(paths: Vec<String>) -> Result<Vec<StorePath>> {
    (paths.iter())
        .map(|p| StorePath::parse(p).map_err(Error::from))
        .collect()
}
