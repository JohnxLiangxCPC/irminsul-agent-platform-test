//! A statically bounded fork and one all-success join. The compiler and
//! runtime use the same branch names and projections, independent of timing.
use super::*;
use std::collections::{BTreeMap, BTreeSet};

impl Branch {
    pub fn input(&self) -> &Input {
        match self {
            Self::Model { input, .. } | Self::McpRead { input, .. } => input,
        }
    }

    fn fields(&self) -> Fields {
        match self {
            Self::Model { fields, .. } => fields.clone(),
            Self::McpRead { max_bytes, .. } => Fields::from([(
                "text".into(),
                Field::Text {
                    max_bytes: *max_bytes,
                },
            )]),
        }
    }

    pub fn result(&self, bytes: &[u8]) -> Result<Record, Error> {
        if bytes.len() > MAX_BYTES {
            return Err(Error::Result);
        }
        let value = json::decode(bytes).map_err(|_| Error::Result)?;
        let output: Record = serde_json::from_value(value).map_err(|_| Error::Result)?;
        transition::check(&self.fields(), &output)?;
        if output
            .values()
            .any(|v| v.as_str().is_some_and(|s| s.contains('\0')))
        {
            return Err(Error::Result);
        }
        Ok(output)
    }
}

impl Merge {
    pub(crate) fn shape(&self, branches: &BTreeMap<String, Branch>) -> Result<Fields, Error> {
        let mut types = BTreeMap::new();
        for (name, branch) in branches {
            let fields = branch.fields();
            graph::check_fields(&fields)?;
            types.insert(name.as_str(), fields);
        }
        let mut used = BTreeSet::new();
        let mut shape = Fields::new();
        for (key, source) in &self.fields {
            let (name, field) = source.split_once('.').ok_or(Error::Parallel)?;
            let ty = types
                .get(name)
                .and_then(|f| f.get(field))
                .ok_or(Error::Parallel)?;
            used.insert(name);
            shape.insert(key.clone(), ty.clone());
        }
        if used.len() != branches.len() {
            return Err(Error::Parallel);
        }
        Ok(shape)
    }
}

impl Snapshot {
    /// Project from the verified prefix once. The runtime hands each
    /// branch only its own record.
    pub fn fork(&self, id: &str, path: &[Visit]) -> Result<BTreeMap<String, Record>, Error> {
        let Node::Parallel { branches, .. } = self.path(id, path)? else {
            return Err(Error::Parallel);
        };
        branches
            .iter()
            .map(|(name, b)| Ok((name.clone(), transition::project_input(b.input(), path)?)))
            .collect()
    }

    pub fn join(&self, id: &str, results: &BTreeMap<String, Record>) -> Result<Record, Error> {
        let Some(Node::Parallel {
            branches, merge, ..
        }) = self.graph().nodes.get(id)
        else {
            return Err(Error::Parallel);
        };
        if !branches.keys().eq(results.keys()) {
            return Err(Error::Parallel);
        }
        for (name, branch) in branches {
            transition::check(&branch.fields(), &results[name])?;
        }
        let mut output = Record::new();
        for (key, source) in &merge.fields {
            let (branch, field) = source.split_once('.').ok_or(Error::Parallel)?;
            let value = results
                .get(branch)
                .and_then(|v| v.get(field))
                .ok_or(Error::Parallel)?;
            output.insert(key.clone(), value.clone());
        }
        transition::check(&self.shapes[id], &output)?;
        if json!(output).to_string().len() > MAX_BYTES {
            return Err(Error::Result);
        }
        Ok(output)
    }
}
