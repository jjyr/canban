use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    policy::McpCapabilityDomain,
    protocol::{McpToolDescriptor, ToolAnnotations},
};

/// Declarative specification of a single MCP tool registered in [`ToolsetRegistry`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpToolSpec {
    pub name: String,
    pub toolset: String,
    pub domain: McpCapabilityDomain,
    pub description: String,
    pub input_schema: Value,
    #[serde(default)]
    pub high_risk_write: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<ToolAnnotations>,
}

impl McpToolSpec {
    pub fn to_descriptor(&self) -> McpToolDescriptor {
        let annotations = self.annotations.clone().unwrap_or_else(|| ToolAnnotations {
            read_only_hint: Some(self.domain == McpCapabilityDomain::Read && !self.high_risk_write),
            destructive_hint: Some(self.high_risk_write),
        });
        McpToolDescriptor {
            name: self.name.clone(),
            description: self.description.clone(),
            input_schema: self.input_schema.clone(),
            annotations: Some(annotations),
        }
    }
}

/// Deterministic registry of pluggable MCP tools grouped by toolset name.
#[derive(Clone, Debug, Default)]
pub struct ToolsetRegistry {
    tools: BTreeMap<String, McpToolSpec>,
}

impl ToolsetRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a single tool specification, rejecting empty names/toolsets or duplicates.
    pub fn register(&mut self, spec: McpToolSpec) -> Result<()> {
        if spec.name.trim().is_empty() {
            bail!("MCP tool name must not be empty");
        }
        if spec.toolset.trim().is_empty() {
            bail!("MCP tool '{}' must declare a non-empty toolset", spec.name);
        }
        if self.tools.contains_key(&spec.name) {
            bail!("duplicate MCP tool registration for '{}'", spec.name);
        }
        self.tools.insert(spec.name.clone(), spec);
        Ok(())
    }

    /// Registers multiple tool specifications in order.
    pub fn register_many<I>(&mut self, specs: I) -> Result<()>
    where
        I: IntoIterator<Item = McpToolSpec>,
    {
        for spec in specs {
            self.register(spec)?;
        }
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<&McpToolSpec> {
        self.tools.get(name)
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// Returns all registered tools in deterministic lexicographic order by tool name.
    pub fn list_all(&self) -> Vec<&McpToolSpec> {
        self.tools.values().collect()
    }

    /// Returns tools whose `toolset` is present in `enabled_toolsets`, in deterministic order.
    pub fn list_for_toolsets(&self, enabled_toolsets: &[String]) -> Vec<&McpToolSpec> {
        self.tools
            .values()
            .filter(|spec| enabled_toolsets.iter().any(|t| t == &spec.toolset))
            .collect()
    }

    /// Returns wire-ready MCP tool descriptors filtered by `enabled_toolsets`.
    pub fn descriptors_for_toolsets(&self, enabled_toolsets: &[String]) -> Vec<McpToolDescriptor> {
        self.list_for_toolsets(enabled_toolsets)
            .into_iter()
            .map(McpToolSpec::to_descriptor)
            .collect()
    }

    /// Returns the deduplicated, sorted list of registered toolset names.
    pub fn toolsets(&self) -> Vec<String> {
        let unique: BTreeSet<&str> = self.tools.values().map(|s| s.toolset.as_str()).collect();
        unique.into_iter().map(str::to_owned).collect()
    }
}
