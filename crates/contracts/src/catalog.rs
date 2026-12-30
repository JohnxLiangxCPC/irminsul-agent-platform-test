//! Authorized catalog data supplied by the application, never by a draft.

#[derive(Clone, PartialEq, Eq)]
pub struct ProjectScope {
    pub tenant: String,
    pub project: String,
}

pub struct Catalog {
    pub scope: ProjectScope,
    pub connection_ref: String,
    pub models: Vec<ModelCapability>,
    pub tools: Vec<CatalogTool>,
}

pub struct ModelCapability {
    pub alias: String,
    pub tool_calling: bool,
    pub max_output_tokens: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    Read,
    Write,
}

#[derive(Clone)]
pub struct CatalogTool {
    pub namespace: String,
    pub name: String,
    pub target_id: String,
    pub effect: Option<Effect>,
    pub schema_digest: Option<[u8; 32]>,
}
