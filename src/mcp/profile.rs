use std::collections::BTreeSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolCapability {
    Read,
    Write,
}

pub const TOOL_CAPABILITIES: &[(&str, ToolCapability)] = &[
    ("exec", ToolCapability::Write),
    ("read_file", ToolCapability::Read),
    ("write_file", ToolCapability::Write),
    ("list_dir", ToolCapability::Read),
    ("stat", ToolCapability::Read),
    ("remove", ToolCapability::Write),
    ("grep", ToolCapability::Read),
    ("glob", ToolCapability::Read),
    ("upload", ToolCapability::Write),
    ("download", ToolCapability::Write),
    ("apply_patch", ToolCapability::Write),
];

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
        McpProfile::Full => TOOL_CAPABILITIES
            .iter()
            .map(|(name, _)| (*name).to_string())
            .collect(),
        McpProfile::ReadOnly => TOOL_CAPABILITIES
            .iter()
            .filter(|(_, capability)| *capability == ToolCapability::Read)
            .map(|(name, _)| (*name).to_string())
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
        let names: BTreeSet<&str> = TOOL_CAPABILITIES.iter().map(|(name, _)| *name).collect();
        assert_eq!(names.len(), TOOL_CAPABILITIES.len());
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
        assert_eq!(set.len(), TOOL_CAPABILITIES.len());
    }
}
