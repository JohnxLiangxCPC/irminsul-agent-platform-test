//! Pure compilation for private Skill staging. A valid package carries
//! neither registry approval nor authority to invoke its declared tools.
mod diff;
mod text;
pub use diff::{Changes, FileChange};

use definition::{content_digest, sensitive_text};
use semver::Version;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;
use thiserror::Error;

pub const SCHEMA: &str = include_str!("../../../spec/schemas/skill-package-v1.json");
pub const MAX_BYTES: usize = 128 * 1024;

static VALIDATOR: LazyLock<jsonschema::Validator> = LazyLock::new(|| {
    let schema = serde_json::from_str(SCHEMA).expect("embedded Skill schema is JSON");
    jsonschema::validator_for(&schema).expect("embedded Skill schema is valid")
});

/// Stable diagnostics. Never copy file contents, names or parser messages.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum Error {
    #[error("invalid Skill package")]
    Format,
    #[error("an exact semantic version is required")]
    Version,
    #[error("invalid Skill file set or reference")]
    Reference,
    #[error("unsafe Skill content")]
    Content,
    #[error("Skill package differs from the frozen bytes or digest")]
    Integrity,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Document {
    api_version: String,
    kind: String,
    metadata: Metadata,
    spec: Spec,
    files: Vec<File>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Metadata {
    name: String,
    version: String,
    change_summary: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Spec {
    tools: Vec<Tool>,
    references: Vec<String>,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct Tool {
    pub namespace: String,
    pub name: String,
    pub effect: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct File {
    pub path: String,
    pub content: String,
}

/// Constructible only through validation. The serialized field order is part
/// of the v1 digest contract. Keep the private content out of Debug output.
pub struct Package {
    document: Document,
    canonical: Vec<u8>,
    digest: String,
}

impl Package {
    pub fn parse(input: &[u8]) -> Result<Self, Error> {
        if input.len() > MAX_BYTES {
            return Err(Error::Format);
        }
        // Check the original JSON shape (including object vs array), then
        // deserialize the original bytes so duplicate keys cannot disappear.
        let value = serde_json::from_slice(input).map_err(|_| Error::Format)?;
        if !VALIDATOR.is_valid(&value) {
            return Err(Error::Format);
        }
        let mut document: Document = serde_json::from_slice(input).map_err(|_| Error::Format)?;
        let metadata = &mut document.metadata;
        let version = Version::parse(&metadata.version).map_err(|_| Error::Version)?;
        if version.to_string() != metadata.version {
            return Err(Error::Version);
        }
        let spec = &mut document.spec;
        spec.tools.sort();
        spec.references.sort();
        document.files.sort_by(|a, b| a.path.cmp(&b.path));

        let paths = document.files.iter().map(|file| file.path.as_str());
        let declared =
            std::iter::once("SKILL.md").chain(spec.references.iter().map(String::as_str));
        if !paths.eq(declared) || spec.references.iter().any(|path| text::reserved(path)) {
            return Err(Error::Reference);
        }

        if sensitive_text(&metadata.name)
            || sensitive_text(&metadata.version)
            || spec
                .tools
                .iter()
                .any(|tool| sensitive_text(&tool.namespace) || sensitive_text(&tool.name))
        {
            return Err(Error::Content);
        }
        text::validate(&mut metadata.change_summary, "", &[])?;
        for file in &mut document.files {
            if sensitive_text(&file.path) {
                return Err(Error::Content);
            }
            text::validate(&mut file.content, &file.path, &spec.references)?;
        }
        let canonical = serde_json::to_vec(&document).map_err(|_| Error::Format)?;
        let digest = content_digest(&canonical);
        Ok(Self {
            document,
            canonical,
            digest,
        })
    }

    /// Recheck a private snapshot. Even an equivalent noncanonical rewrite
    /// must go back through staging.
    pub fn restore(bytes: &[u8], expected_digest: &str) -> Result<Self, Error> {
        let package = Self::parse(bytes)?;
        if package.canonical != bytes || package.digest != expected_digest {
            return Err(Error::Integrity);
        }
        Ok(package)
    }

    pub fn canonical(&self) -> &[u8] {
        &self.canonical
    }

    pub fn digest(&self) -> &str {
        &self.digest
    }

    pub fn name(&self) -> &str {
        &self.document.metadata.name
    }

    pub fn version(&self) -> &str {
        &self.document.metadata.version
    }

    pub fn change_summary(&self) -> &str {
        &self.document.metadata.change_summary
    }

    pub fn tools(&self) -> &[Tool] {
        &self.document.spec.tools
    }

    pub fn files(&self) -> &[File] {
        &self.document.files
    }
}
