pub const ROW_LABELS: &[&str] = &[
    "provider",
    "sandbox",
    "shell",
    "egress",
    "config",
    "permissions",
    "allow rules",
    "sessions",
    "mcp",
    "skills",
    "memory",
    "secrets audit",
    "key helper",
    "gateway",
    "runtime",
    "features",
    "colour",
];

pub fn label_of(line: &str) -> &str {
    line.split_once(": ").map_or(line, |(label, _)| label)
}
