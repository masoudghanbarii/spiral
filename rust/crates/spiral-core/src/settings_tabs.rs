//! The tabs of the Settings screen: their order, their groups, and which
//! of them a search leaves.

/// One tab, in the order the side list shows them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub enum SettingsTab {
    #[default]
    Account,
    SpiralAgent,
    Profiles,
    McpServers,
    Knowledge,
    CliAgents,
    Billing,
    Indexing,
    Editor,
    Environments,
    ApiKeys,
    Connectors,
    Teams,
    Appearance,
    Features,
    Shortcuts,
    ShellIntegration,
    Referrals,
    SharedBlocks,
    Drive,
    Privacy,
    About,
}

/// One line of the side list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entry {
    /// A heading over the grouped tabs that follow it.
    Group(&'static str),
    Tab {
        tab: SettingsTab,
        /// Under a heading.
        grouped: bool,
    },
}

const AGENTS: &str = "Agents";
const CODE: &str = "Code";
const CLOUD: &str = "Cloud platform";

impl SettingsTab {
    pub const ALL: [SettingsTab; 22] = [
        Self::Account,
        Self::SpiralAgent,
        Self::Profiles,
        Self::McpServers,
        Self::Knowledge,
        Self::CliAgents,
        Self::Billing,
        Self::Indexing,
        Self::Editor,
        Self::Environments,
        Self::ApiKeys,
        Self::Connectors,
        Self::Teams,
        Self::Appearance,
        Self::Features,
        Self::Shortcuts,
        Self::ShellIntegration,
        Self::Referrals,
        Self::SharedBlocks,
        Self::Drive,
        Self::Privacy,
        Self::About,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Account => "Account",
            Self::SpiralAgent => "Spiral Agent",
            Self::Profiles => "Profiles",
            Self::McpServers => "MCP servers",
            Self::Knowledge => "Knowledge",
            Self::CliAgents => "Third party CLI agents",
            Self::Billing => "Billing and usage",
            Self::Indexing => "Indexing and projects",
            Self::Editor => "Editor and Code Review",
            Self::Environments => "Environments",
            Self::ApiKeys => "API keys",
            Self::Connectors => "Connectors",
            Self::Teams => "Teams",
            Self::Appearance => "Appearance",
            Self::Features => "Features",
            Self::Shortcuts => "Shortcuts",
            Self::ShellIntegration => "Shell integration",
            Self::Referrals => "Referrals",
            Self::SharedBlocks => "Shared blocks",
            Self::Drive => "Spiral Drive",
            Self::Privacy => "Privacy",
            Self::About => "About",
        }
    }

    pub fn group(self) -> Option<&'static str> {
        match self {
            Self::SpiralAgent
            | Self::Profiles
            | Self::McpServers
            | Self::Knowledge
            | Self::CliAgents => Some(AGENTS),
            Self::Indexing | Self::Editor => Some(CODE),
            Self::Environments | Self::ApiKeys => Some(CLOUD),
            _ => None,
        }
    }
}

/// The tabs whose name, or whose group's name, contains `query`.
pub fn matching(query: &str) -> Vec<SettingsTab> {
    let needle = query.trim().to_lowercase();
    let holds = |words: &str| words.to_lowercase().contains(&needle);
    SettingsTab::ALL
        .into_iter()
        .filter(|tab| {
            // The menu and the Mac call them keyboard shortcuts.
            let other = *tab == SettingsTab::Shortcuts && holds("Keyboard shortcuts");
            other || holds(tab.label()) || tab.group().is_some_and(holds)
        })
        .collect()
}

/// The side list for `query`: the tabs it leaves, under their headings.
pub fn entries(query: &str) -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut open = None;
    for tab in matching(query) {
        let group = tab.group();
        if let Some(name) = group.filter(|_| group != open) {
            entries.push(Entry::Group(name));
        }
        open = group;
        entries.push(Entry::Tab {
            tab,
            grouped: group.is_some(),
        });
    }
    entries
}

/// The tab `step` places from `from` in the list `query` leaves.
pub fn step(query: &str, from: SettingsTab, step: isize) -> Option<SettingsTab> {
    let tabs = matching(query);
    let to = match tabs.iter().position(|tab| *tab == from) {
        Some(at) => at
            .saturating_add_signed(step)
            .min(tabs.len().saturating_sub(1)),
        None => 0,
    };
    tabs.get(to).copied()
}

/// The friend's address in `text`, when it reads as one. It does not say
/// the address exists.
pub fn friend_address(text: &str) -> Option<&str> {
    let address = text.trim();
    let (name, domain) = address.split_once('@')?;
    let spaced = address.chars().any(|c| c.is_whitespace() || c == ',');
    let dotted = domain.contains('.') && domain.split('.').all(|part| !part.is_empty());
    (!name.is_empty() && !spaced && !domain.contains('@') && dotted).then_some(address)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_whole_list_has_every_tab_once_under_three_headings() {
        let entries = entries("");
        let groups: Vec<_> = entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Group(name) => Some(*name),
                Entry::Tab { .. } => None,
            })
            .collect();
        assert_eq!(groups, ["Agents", "Code", "Cloud platform"]);
        assert_eq!(entries.len(), SettingsTab::ALL.len() + groups.len());
    }

    #[test]
    fn a_search_keeps_the_heading_of_what_it_finds() {
        assert_eq!(
            entries("mcp"),
            [
                Entry::Group("Agents"),
                Entry::Tab {
                    tab: SettingsTab::McpServers,
                    grouped: true
                }
            ]
        );
        assert_eq!(matching("cloud platform").len(), 2);
        assert!(entries("nothing like this").is_empty());
    }

    #[test]
    fn a_step_stays_in_the_list() {
        let first = SettingsTab::Account;
        assert_eq!(step("", first, -1), Some(first));
        assert_eq!(step("", first, 1), Some(SettingsTab::SpiralAgent));
        assert_eq!(step("", SettingsTab::About, 1), Some(SettingsTab::About));
        assert_eq!(step("api", first, 1), Some(SettingsTab::ApiKeys));
        assert_eq!(step("nothing like this", first, 1), None);
    }

    #[test]
    fn only_an_address_reads_as_a_friends() {
        assert_eq!(friend_address(" a@b.co "), Some("a@b.co"));
        for wrong in [
            "",
            "a",
            "a@b",
            "@b.co",
            "a@.co",
            "a@b.",
            "a b@c.de",
            "a@b@c.de",
            "a@b.co,d@e.fr",
        ] {
            assert_eq!(friend_address(wrong), None, "{wrong}");
        }
    }
}
