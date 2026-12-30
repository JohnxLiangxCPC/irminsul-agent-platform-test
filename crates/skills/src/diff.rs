//! Private comparisons of verified package contents. Keep these out of audit delivery.
use crate::{Error, Package, Tool};
use serde::Serialize;
use std::collections::BTreeSet;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Changes {
    pub previous_summary: Option<String>,
    pub change_summary: String,
    pub tools_added: Vec<Tool>,
    pub tools_removed: Vec<Tool>,
    pub files: Vec<FileChange>,
}

#[derive(Serialize)]
pub struct FileChange {
    pub path: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

fn difference(left: &[Tool], right: &[Tool]) -> Vec<Tool> {
    left.iter()
        .filter(|item| right.binary_search(item).is_err())
        .cloned()
        .collect()
}

impl Package {
    /// A missing baseline represents an initial release. Callers select the
    /// comparison revision within the same project before loading its bytes.
    pub fn changes_from(&self, base: Option<&Self>) -> Result<Changes, Error> {
        if base.is_some_and(|old| old.name() != self.name()) {
            return Err(Error::Integrity);
        }
        let previous = base.map(Self::files).unwrap_or_default();
        let old_tools = base.map(Self::tools).unwrap_or_default();
        let paths = previous
            .iter()
            .chain(self.files())
            .map(|file| &file.path)
            .collect::<BTreeSet<_>>();
        let files = paths
            .into_iter()
            .filter_map(|path| {
                let before = previous
                    .iter()
                    .find(|f| &f.path == path)
                    .map(|f| &f.content);
                let after = self
                    .files()
                    .iter()
                    .find(|f| &f.path == path)
                    .map(|f| &f.content);
                (before != after).then(|| FileChange {
                    path: path.clone(),
                    before: before.cloned(),
                    after: after.cloned(),
                })
            })
            .collect();
        Ok(Changes {
            previous_summary: base.map(|p| p.change_summary().to_owned()),
            change_summary: self.change_summary().to_owned(),
            tools_added: difference(self.tools(), old_tools),
            tools_removed: difference(old_tools, self.tools()),
            files,
        })
    }
}
