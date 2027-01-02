//! Issue #4992: which agents may name MCP servers, and which names.

use spiral_core::harness::Roster;

fn roster(program: &str, servers: &str) -> Result<Roster, String> {
    Roster::parse(&format!(
        "[agents.a]\nprogram = '{program}'\nmcp = {servers}\n"
    ))
}

#[test]
fn only_claude_names_servers_and_each_once_by_a_free_name() {
    assert!(roster("claude", "['docs', 'my_tracker-2']").is_ok());
    for (program, servers) in [
        ("codex", "['docs']"),
        ("claude", "['docs', 'docs']"),
        ("claude", "['a b']"),
        ("claude", "['computer-use']"),
    ] {
        assert!(roster(program, servers).is_err(), "{program} {servers}");
    }
}
