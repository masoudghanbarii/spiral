//! The Connect sheet: what it says and offers at each step of connecting one
//! service, as the Kite frame "Connect GitHub sheet" words it.

use super::{Connection, Flow, Manifest, Reach};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Step {
    #[default]
    Ready,
    /// No sign-in is possible: the person makes a key.
    Key,
    /// A pasted key is being tried.
    Checking,
    /// Signing in; with the code to type, where the service wants one.
    Waiting(Option<String>),
    Failed(String),
    Connected(Connection),
}

/// What a button or link of the sheet does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Does {
    Close,
    Authorize,
    /// Go to the page where a key is made.
    MakeKey,
    CopyCommand,
    /// Paste a key in place of signing in.
    UseToken,
    /// Try the pasted key and connect with it.
    SaveToken,
    Disconnect,
    /// Change which projects may use it.
    Reach,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sheet {
    pub manifest: &'static Manifest,
    pub step: Step,
    pub reach: Reach,
    /// The connection that stood when the sheet opened. Connecting again
    /// keeps to its host and its scopes: nobody agreed to more.
    pub was: Option<Connection>,
    /// The project the person is in, if any.
    pub project: Option<String>,
}

/// A paragraph with one part to press.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Words {
    pub before: String,
    pub link: &'static str,
    pub after: &'static str,
}

impl Sheet {
    fn name(&self) -> &str {
        &self.manifest.name
    }

    pub fn title(&self) -> String {
        match self.step {
            Step::Connected(_) => format!("{} is connected", self.name()),
            _ => format!("Connect {}", self.name()),
        }
    }

    /// Whether it is something on this computer, without a sign-in.
    fn local(&self) -> bool {
        let auth = self.manifest.auth();
        auth.is_some_and(|auth| auth.flow == Flow::Local)
    }

    /// Whether a browser can sign in to it at all.
    fn signs_in(&self) -> bool {
        let flow = self.manifest.auth().map(|auth| auth.flow);
        matches!(flow, Some(Flow::Device | Flow::Pkce))
    }

    /// Whether a key alone connects it. One that also wants a host or an
    /// account's email is connected from a terminal.
    pub fn takes_token(&self) -> bool {
        self.manifest.auth().is_some_and(|auth| {
            let host_known = self.host().is_some() || auth.host.as_deref() != Some("");
            auth.flow != Flow::Local && auth.header != super::Header::Basic && host_known
        })
    }

    fn here(&self) -> bool {
        let Reach::Projects(projects) = &self.reach else {
            return false;
        };
        let project = self.project.as_ref();
        project.is_some_and(|project| projects.contains(project))
    }

    /// The paragraph under the title.
    pub fn words(&self) -> Words {
        let name = self.name();
        let connected = match &self.step {
            Step::Connected(one) => Some(&one.account),
            _ => None,
        };
        let start = match (&self.step, connected) {
            (_, Some(folder)) if self.local() && folder.starts_with('/') => {
                format!("Allowed in {folder}")
            }
            (_, Some(_)) if self.local() => "Allowed on this computer".to_string(),
            (_, Some(account)) => format!("Connected as {account}"),
            (Step::Key, _) => {
                format!("You make the key at {name}. Spiral uses it for only these scopes")
            }
            _ if self.local() => {
                format!("{name} works on this computer, so there is no sign-in. Spiral may do only this")
            }
            _ => format!("One click, no tokens to paste. Spiral asks {name} for only these scopes"),
        };
        let (before, link, after) = match &self.reach {
            _ if self.project.is_none() => (format!("{start}."), "", ""),
            Reach::Shared => (
                format!("{start}, shared across projects unless you "),
                "limit it to this project",
                ".",
            ),
            Reach::Projects(_) if self.here() => (
                format!("{start}, for this project only. "),
                "Share it across projects",
                ".",
            ),
            Reach::Projects(_) => (
                format!("{start}, for other projects. "),
                "Allow it in this project",
                ".",
            ),
        };
        Words {
            before,
            link,
            after,
        }
    }

    /// The reach after a press on the link.
    pub fn turned(&self) -> Reach {
        let Some(project) = &self.project else {
            return self.reach.clone();
        };
        match &self.reach {
            Reach::Shared => Reach::Projects(vec![project.clone()]),
            Reach::Projects(_) if self.here() => Reach::Shared,
            Reach::Projects(others) => {
                let others = others.iter().chain([project]);
                Reach::Projects(others.cloned().collect())
            }
        }
    }

    /// Whether a scope is given, or will be.
    pub fn has(&self, scope: &str) -> bool {
        let given = match &self.step {
            Step::Connected(one) => Some(one),
            _ => self.was.as_ref(),
        };
        given.is_none_or(|one| one.scopes.iter().any(|other| other == scope))
    }

    /// The scopes a sign-in asks for.
    pub fn scopes(&self) -> Vec<String> {
        let all = self.manifest.scopes.iter().map(|scope| scope.id.clone());
        all.filter(|scope| self.has(scope)).collect()
    }

    /// The service's own address, where it is not the usual one.
    pub fn host(&self) -> Option<&str> {
        self.was.as_ref()?.host.as_deref()
    }

    /// The page where a key is made.
    pub fn page(&self) -> Option<String> {
        let auth = self.manifest.auth()?;
        Some(auth.at(&auth.page, self.host()))
    }

    /// The small print; `true` when it says something went wrong.
    pub fn foot(&self) -> (String, bool) {
        let name = self.name();
        match &self.step {
            Step::Failed(why) => (why.clone(), true),
            Step::Connected(one) if one.expired => {
                let words = format!("{name} no longer accepts the key. Reconnect to go on.");
                (words, true)
            }
            Step::Waiting(Some(code)) => {
                let words = format!(
                    "Type {code} on the page that opened. It is on your clipboard. Spiral goes on by itself."
                );
                (words, false)
            }
            Step::Checking => (format!("Checking the key with {name}."), false),
            Step::Waiting(None) => {
                let words = "Finish in your browser. Spiral goes on by itself.";
                (words.to_string(), false)
            }
            _ => {
                let words = format!(
                    "Secrets are references and scopes, never values. Disconnect any time; factory blocks using {name} will show Needs attention."
                );
                (words, false)
            }
        }
    }

    /// The buttons, left to right; the last one is gold.
    pub fn buttons(&self) -> Vec<(String, Does)> {
        let cancel = || ("Cancel".to_string(), Does::Close);
        let name = self.name();
        let verb = if self.local() { "Allow" } else { "Authorize" };
        match &self.step {
            Step::Ready | Step::Failed(_) => {
                let token = (self.signs_in() && self.takes_token())
                    .then(|| ("Use a token".into(), Does::UseToken));
                // With no sign-in to be had, the token is the way back.
                let key_only = self.manifest.auth().is_some_and(|a| a.flow == Flow::None);
                let sign_in = match key_only {
                    true => ("Try again".into(), Does::Authorize),
                    false => (format!("{verb} {name}"), Does::Authorize),
                };
                let all = [Some(cancel()), token, Some(sign_in)];
                all.into_iter().flatten().collect()
            }
            Step::Waiting(_) | Step::Checking => vec![cancel()],
            Step::Key => {
                let page = self.page().is_some_and(|page| !page.is_empty());
                let make = page.then(|| ("Make a key".into(), Does::MakeKey));
                let last = if self.takes_token() {
                    ("Connect".into(), Does::SaveToken)
                } else {
                    ("Copy command".into(), Does::CopyCommand)
                };
                let all = [Some(cancel()), make, Some(last)];
                all.into_iter().flatten().collect()
            }
            Step::Connected(one) => {
                let mut all = vec![("Disconnect".into(), Does::Disconnect)];
                if one.expired {
                    all.push(("Close".into(), Does::Close));
                    all.push((format!("Reconnect {name}"), Does::Authorize));
                } else {
                    all.push(("Reconnect".into(), Does::Authorize));
                    all.push(("Done".into(), Does::Close));
                }
                all
            }
        }
    }

    /// The command that takes a key in a terminal.
    pub fn command(&self) -> String {
        let auth = self.manifest.auth();
        let id = &self.manifest.id;
        let mut out = format!("spiral connect {id}");
        let quoted = |text: &str| format!("'{}'", text.replace('\'', "'\\''"));
        let basic = auth.is_some_and(|auth| auth.header == super::Header::Basic);
        match self.host() {
            Some(host) => out.push_str(&format!(" --host {}", quoted(host))),
            None if basic => out.push_str(" --host SITE.atlassian.net"),
            None if auth.is_some_and(|auth| auth.host.as_deref() == Some("")) => {
                out.push_str(" --host HOST");
            }
            None => {}
        }
        match self.was.as_ref().filter(|_| basic) {
            Some(was) => out.push_str(&format!(" --account {}", quoted(&was.account))),
            None if basic => out.push_str(" --account EMAIL"),
            None => {}
        }
        if self.was.is_some() {
            for scope in self.scopes() {
                out.push_str(&format!(" --scope {scope}"));
            }
        }
        let projects = match &self.reach {
            Reach::Shared => &[],
            Reach::Projects(projects) => projects.as_slice(),
        };
        for project in projects {
            out.push_str(&format!(" --project {}", quoted(project)));
        }
        out + " --key-stdin"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connectors::manifests;

    fn sheet(step: Step, reach: Reach) -> Vec<Sheet> {
        let github = manifests().iter().filter(|one| one.id == "github");
        let sheets = github.map(|manifest| Sheet {
            manifest,
            step: step.clone(),
            reach: reach.clone(),
            was: None,
            project: Some("/it's".into()),
        });
        sheets.collect()
    }

    #[test]
    fn the_sheet_says_what_the_frame_says() {
        for sheet in sheet(Step::Ready, Reach::Shared) {
            let Words {
                before,
                link,
                after,
            } = sheet.words();
            assert_eq!(
                format!("{before}{link}{after}"),
                "One click, no tokens to paste. Spiral asks GitHub for only these scopes, shared across projects unless you limit it to this project."
            );
            assert_eq!(sheet.title(), "Connect GitHub");
            let labels: Vec<String> = sheet.buttons().into_iter().map(|one| one.0).collect();
            assert_eq!(labels, ["Cancel", "Use a token", "Authorize GitHub"]);
        }
    }

    #[test]
    fn connecting_again_keeps_the_host_and_asks_for_no_more() {
        let one = |id: &str, scope: &str, host: Option<&str>| {
            let was = Connection {
                scopes: vec![scope.into()],
                host: host.map(str::to_string),
                account: "ada@acme.test".into(),
                expired: true,
                ..Connection::default()
            };
            let manifest = manifests().iter().find(|one| one.id == id);
            manifest.map(|manifest| Sheet {
                manifest,
                step: Step::Key,
                reach: Reach::Shared,
                was: Some(was),
                project: None,
            })
        };
        let github = one("github", "github-repo", None);
        assert_eq!(
            github.map(|sheet| (sheet.scopes(), sheet.has("github-code"))),
            Some((vec!["github-repo".to_string()], false))
        );
        let gitlab = one("gitlab", "gitlab-mr", Some("git.acme.com"));
        let gitlab = gitlab.map(|sheet| (sheet.command(), sheet.page().unwrap_or_default()));
        let (command, page) = gitlab.unwrap_or_default();
        assert_eq!(
            command,
            "spiral connect gitlab --host 'git.acme.com' --scope gitlab-mr --key-stdin"
        );
        assert!(page.starts_with("https://git.acme.com/"), "{page}");
        let jira = one("jira", "jira-issues", Some("acme.atlassian.net"));
        assert_eq!(
            jira.map(|sheet| sheet.command()).unwrap_or_default(),
            "spiral connect jira --host 'acme.atlassian.net' --account 'ada@acme.test' --scope jira-issues --key-stdin"
        );
    }

    #[test]
    fn a_connection_is_limited_shared_and_allowed_here() {
        let mut reach = Reach::Projects(vec!["/other".into()]);
        let mut seen = Vec::new();
        for _ in 0..3 {
            for sheet in sheet(Step::Key, reach.clone()) {
                seen.push(sheet.words().link);
                reach = sheet.turned();
            }
        }
        assert_eq!(
            seen,
            [
                "Allow it in this project",
                "Share it across projects",
                "limit it to this project"
            ]
        );
        assert_eq!(reach, Reach::Projects(vec!["/it's".into()]));
        for sheet in sheet(Step::Key, reach) {
            assert_eq!(
                sheet.command(),
                r"spiral connect github --project '/it'\''s' --key-stdin"
            );
        }
    }
}
