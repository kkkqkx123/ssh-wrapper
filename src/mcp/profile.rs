use std::collections::BTreeSet;

use crate::tool::definition::{find_tool, tool_definitions, ToolRiskLevel};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolCapability {
    Read,
    Write,
}

pub fn tool_capability(name: &str) -> Option<ToolCapability> {
    find_tool(name).map(|definition| match definition.risk_level {
        ToolRiskLevel::ReadOnly => ToolCapability::Read,
        ToolRiskLevel::Write | ToolRiskLevel::Execute => ToolCapability::Write,
    })
}

pub fn all_tool_names() -> BTreeSet<String> {
    tool_definitions()
        .into_iter()
        .map(|definition| definition.name.to_string())
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum McpProfile {
    Full,
    #[default]
    ReadOnly,
}

impl McpProfile {
    pub fn parse(value: &str) -> Self {
        match value {
            "full" => Self::Full,
            _ => Self::ReadOnly,
        }
    }
}

pub fn resolve_allowed_tools(
    profile: McpProfile,
    enabled_tools: Option<&[String]>,
) -> BTreeSet<String> {
    let profile_set: BTreeSet<String> = match profile {
        McpProfile::Full => all_tool_names(),
        McpProfile::ReadOnly => all_tool_names()
            .into_iter()
            .filter(|name| tool_capability(name) == Some(ToolCapability::Read))
            .collect(),
    };
    match enabled_tools {
        None => profile_set,
        Some(list) => {
            let explicit: BTreeSet<&str> = list.iter().map(String::as_str).collect();
            profile_set
                .into_iter()
                .filter(|name| explicit.contains(name.as_str()))
                .collect()
        }
    }
}

pub fn is_allowed(allowed: &BTreeSet<String>, tool: &str) -> bool {
    allowed.contains(tool)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_table_has_unique_names() {
        let names = all_tool_names();
        assert!(!names.is_empty());
        assert!(names.contains("read_file"));
        assert!(names.contains("exec"));
    }

    #[test]
    fn capability_follows_risk_level() {
        assert_eq!(tool_capability("read_file"), Some(ToolCapability::Read));
        assert_eq!(tool_capability("list_dir"), Some(ToolCapability::Read));
        assert_eq!(tool_capability("exec"), Some(ToolCapability::Write));
        assert_eq!(tool_capability("write_file"), Some(ToolCapability::Write));
        assert_eq!(tool_capability("unknown_tool"), None);
    }

    #[test]
    fn read_only_excludes_write_tools() {
        let set = resolve_allowed_tools(McpProfile::ReadOnly, None);
        assert!(set.contains("read_file"));
        assert!(!set.contains("exec"));
        assert!(!set.contains("write_file"));
        assert!(!set.contains("unknown_tool"));
    }

    #[test]
    fn full_without_list_allows_everything() {
        let set = resolve_allowed_tools(McpProfile::Full, None);
        assert_eq!(set, all_tool_names());
    }
}
