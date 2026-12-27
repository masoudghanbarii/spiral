//! Blocks that work on this computer (issue #3997): commands, containers,
//! tests, folders and the project's own checkout.
//!
//! A command stands in the file as it is run: what other steps recorded does
//! not go into it, as an agent's words could then be a command of their own.

use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use spiral_core::factory_line::engine::Outcome;
use spiral_core::factory_line::work;
use spiral_core::harness::{Agent, May, Program};

use super::hands::Desk;
use super::tree::{git, is_git, remove, Tree};
use super::Trouble;
use crate::connect::FOLDERS;
use crate::harness::{self, find, Job};

/// How long a command may take when the file does not say.
const MINUTES: u64 = 30;
/// The most of a command's words that a run remembers.
const WORDS: usize = 20_000;

impl Desk<'_> {
    /// A command in the run's folder, as the person's own shell runs it.
    pub(super) fn shell(&self) -> Result<Outcome, Trouble> {
        self.once(|| {
            let run = self.raw("run");
            self.command(&["/bin/sh", "-c", run], None)
                .map_err(|why| (false, why))
        })
    }

    pub(super) fn docker(&self) -> Result<Outcome, Trouble> {
        let image = self.raw("image");
        // A word such as `--privileged` is an option, not an image.
        let odd = |c: char| !(c.is_ascii_alphanumeric() || "./:_-@".contains(c));
        if image.starts_with('-') || image.contains(odd) {
            return Err(Trouble::for_good(format!("`{image}` is no image.")));
        }
        let mut all = self.hands.docker.iter().map(String::as_str);
        let docker = all.find(|one| find(one).is_some());
        let Some(docker) = docker else {
            return Err(Trouble::for_good("Docker is not installed."));
        };
        let tree = self.tree()?;
        let dir = tree.dir.display().to_string();
        // In `--mount` a comma begins the next option.
        if dir.contains(',') {
            return Err(Trouble::for_good(
                "The run's folder has a comma in its name.",
            ));
        }
        let mount = format!("type=bind,src={dir},dst=/work");
        let network = match self.raw("network") {
            "open" => "bridge",
            _ => "none",
        };
        // Its own name, so a run that was cut off leaves nothing to clash
        // with, and the container can be ended with the run.
        let name = format!(
            "spiral-{}-{}-{}",
            self.work.about.id, self.work.step.id, self.work.round
        );
        let mut words = vec![docker, "run", "--rm", "--name", &name];
        words.extend(["--security-opt", "no-new-privileges", "--network", network]);
        // Which repository the folder belongs to is not the container's to say.
        let link = format!("type=bind,src={dir}/.git,dst=/work/.git,readonly");
        words.extend(["--mount", &mount, "--mount", &link, "--workdir", "/work"]);
        words.extend([image, "/bin/sh", "-c", self.raw("run")]);
        let end = || ended(docker, &name);
        end()?;
        let cut = self.began() && tree.strip().map_err(Trouble::for_good)?;
        if cut {
            tree.drop_changes().map_err(Trouble::failed)?;
        }
        // Git would later run what a container wrote into its settings.
        if let Some(inner) = tree.inner().map_err(Trouble::for_good)?.first() {
            return Err(Trouble::for_good(format!(
                "`{}` is a repository inside the run's folder, so no container gets the folder.",
                inner.display()
            )));
        }
        self.once(|| self.command(&words, Some(&end)).map_err(|why| (false, why)))
    }

    /// The tests, on exactly the code that goes out. Spiral runs them, so an
    /// agent's word that they pass is not needed.
    pub(super) fn tests(&self) -> Result<Outcome, Trouble> {
        let commit = self.commit()?;
        let tree = self.tree()?;
        if tree.head().map_err(Trouble::failed)? != commit {
            return Err(Trouble::for_good("The run's folder stands at other code."));
        }
        self.command(&["/bin/sh", "-c", self.raw("run")], None)?;
        let mut out = self.outcome("spiral");
        out.values.insert("checked".into(), commit);
        out.facts.insert("tests-green".into(), true);
        Ok(out)
    }

    /// Run the words in the run's folder and take their answer. `end` makes
    /// sure that the container they started is gone: nothing may write to the
    /// folder while Spiral looks through it.
    fn command(
        &self,
        words: &[&str],
        end: Option<&dyn Fn() -> Result<(), Trouble>>,
    ) -> Result<Outcome, Trouble> {
        let tree = self.tree()?;
        let minutes = match self.raw("minutes") {
            "" => MINUTES,
            text => text
                .parse()
                .ok()
                .filter(|one| (1..=720).contains(one))
                .ok_or_else(|| {
                    Trouble::for_good(format!("`minutes: {text}` is not between 1 and 720."))
                })?,
        };
        let agent = Agent {
            command: words.iter().map(|word| word.to_string()).collect(),
            ..Agent::of(Program::Custom)
        };
        let mut log = self.log()?;
        let link = tree.dir.join(".git");
        let failed = |error: std::io::Error| Trouble::for_good(error.to_string());
        let before = std::fs::read(&link).map_err(failed)?;
        let ran = harness::run(Job {
            agent: &agent,
            may: May::Write,
            dir: &tree.dir,
            prompt: "",
            session: None,
            key: None,
            limit: self.long(Duration::from_secs(minutes * 60)),
            log: &mut log,
            stop: self.work.stop,
        });
        // Git goes where a `.git` says, and runs what the settings there name.
        // So this comes before any call of git.
        let inner = match end {
            Some(end) => {
                end()?;
                tree.strip().map_err(Trouble::for_good)?
            }
            None => false,
        };
        let plain = link.symlink_metadata().is_ok_and(|one| one.is_file());
        let moved = !plain || std::fs::read(&link).ok().as_ref() != Some(&before);
        if moved {
            let _ = remove(&link);
            std::fs::write(&link, &before).map_err(failed)?;
        }
        if inner {
            tree.drop_changes().map_err(Trouble::failed)?;
            return Err(Trouble::for_good(
                "The container made a repository inside the folder. Its work was dropped.",
            ));
        }
        if moved {
            tree.drop_changes().map_err(Trouble::failed)?;
            return Err(Trouble::for_good(
                "The command changed the folder's `.git`. Its work was dropped.",
            ));
        }
        let keep = self.raw("changes") == "keep";
        let ran = ran.map_err(|why| match (self.work.stop)() {
            true => Trouble::Stopped,
            false => Trouble::for_good(why.replacen("Custom", "The command", 1)),
        });
        let mut out = self.outcome("spiral");
        match keep && ran.is_ok() {
            true => {
                let title = format!(
                    "{}: {}",
                    self.work.step.id,
                    work::title(&self.work.about.prompt)
                );
                tree.keep(&title).map_err(Trouble::failed)?;
                self.stands(&tree, &mut out)?;
                if self.value("pr").is_some() {
                    self.publish(&tree, "", &mut out)?;
                }
            }
            // What it left would go into the next agent's commit.
            false => tree.drop_changes().map_err(Trouble::failed)?,
        }
        let mut text = spiral_core::redact::redact(ran?.text.trim());
        if let Some((cut, _)) = text.char_indices().nth(WORDS) {
            text.truncate(cut);
        }
        out.values.insert("answer".into(), text);
        Ok(out)
    }

    /// Copy a file or folder of the run into the folder the person chose.
    pub(super) fn folder(&self) -> Result<Outcome, Trouble> {
        let all = self.connections()?;
        let chosen = all.get(FOLDERS).map(|one| PathBuf::from(&one.account));
        let Some(chosen) = chosen.filter(|dir| dir.is_absolute() && dir.is_dir()) else {
            return Err(Trouble::Blocked(vec![
                "Choose a folder again: the one you allowed is gone".into(),
            ]));
        };
        let tree = self.tree()?;
        let from = inside(&tree.dir, self.raw("from"))?;
        let to = match self.raw("to") {
            "" => inside(&chosen, self.raw("from"))?,
            to => inside(&chosen, to)?,
        };
        let failed = |error: std::io::Error| Trouble::for_good(format!("Copying failed: {error}"));
        let count = copy(&from, &to, &tree.dir, &chosen).map_err(failed)?;
        let mut out = self.outcome("spiral");
        out.values.insert("files".into(), count.to_string());
        Ok(out)
    }

    /// Merge the run's work into the project's own checkout, or tag it.
    pub(super) fn local_git(&self) -> Result<Outcome, Trouble> {
        let project = Path::new(&self.work.about.project);
        let run = |args: &[&str]| git(project, args).map_err(Trouble::for_good);
        let mut out = self.outcome("spiral");
        if self.raw("action") == "tag" {
            let tag = self.text("text").unwrap_or_default();
            let tag = tag.trim();
            let commit = match self.merged() {
                Some(commit) => commit,
                None => self.commit()?,
            };
            let name = format!("refs/tags/{tag}");
            if tag.starts_with('-') || git(project, &["check-ref-format", &name]).is_err() {
                return Err(Trouble::for_good(format!("`{tag}` is no name for a tag.")));
            }
            let there = git(
                project,
                &["rev-parse", "-q", "--verify", &format!("{name}^{{commit}}")],
            );
            match there {
                Ok(there) if there == commit => {}
                Ok(_) => return Err(Trouble::for_good(format!("The tag `{tag}` is taken."))),
                Err(_) => drop(run(&["tag", tag, &commit])?),
            }
            out.values.insert("version".into(), tag.into());
            return Ok(out);
        }
        let commit = self.commit()?;
        if git(project, &["merge-base", "--is-ancestor", &commit, "HEAD"]).is_err() {
            self.agreed(&commit)?;
            let onto = self.tree()?.onto;
            let on = run(&["symbolic-ref", "--short", "HEAD"])?;
            if on != onto {
                return Err(Trouble::for_good(format!(
                    "Your checkout stands on `{on}`, not on `{onto}`."
                )));
            }
            if !run(&[
                "status",
                "--porcelain",
                "--untracked-files=no",
                "--ignore-submodules=dirty",
            ])?
            .is_empty()
            {
                return Err(Trouble::for_good(
                    "Your checkout has changes that are not committed. Nothing was merged.",
                ));
            }
            let title = format!("Merge: {}", work::title(&self.work.about.prompt));
            if let Err(why) = git(project, &["merge", "--no-ff", "-q", "-m", &title, &commit]) {
                let _ = git(project, &["merge", "--abort"]);
                return Err(Trouble::for_good(format!(
                    "The merge did not go through and was taken back: {why}"
                )));
            }
        }
        out.values
            .insert("merged".into(), run(&["rev-parse", "HEAD"])?);
        Ok(out)
    }

    /// The step's own word, as it stands in the file.
    fn raw(&self, field: &str) -> &str {
        self.work.step.text(field).unwrap_or("")
    }

    /// Where the run's code stands now.
    fn stands(&self, tree: &Tree, out: &mut Outcome) -> Result<(), Trouble> {
        let commit = tree.head().map_err(Trouble::failed)?;
        out.values.insert("commit".into(), commit);
        Ok(())
    }
}

/// End a container, whether it is there or not.
fn ended(docker: &str, name: &str) -> Result<(), Trouble> {
    let mut end = std::process::Command::new(find(docker).unwrap_or_default());
    let done = end.args(["rm", "--force", name]).output();
    let done = done.map_err(|error| Trouble::for_good(format!("{docker}: {error}")))?;
    let said = String::from_utf8_lossy(&done.stderr).to_lowercase();
    match done.status.success() || said.contains("no such container") {
        true => Ok(()),
        false => Err(Trouble::for_good(format!(
            "{docker} did not end the container `{name}`: {}",
            spiral_core::redact::redact(said.trim())
        ))),
    }
}

/// `path` under `root`, and nowhere else.
fn inside(root: &Path, path: &str) -> Result<PathBuf, Trouble> {
    let whole = Path::new(path);
    let plain = |part: Component| match part {
        Component::Normal(name) => !is_git(name),
        Component::CurDir => true,
        _ => false,
    };
    match !path.is_empty() && whole.components().all(plain) {
        true => Ok(root.join(whole)),
        false => Err(Trouble::for_good(format!(
            "`{path}` is not a path inside the folder."
        ))),
    }
}

/// Copy files and count them. A link is left out: it could lead anywhere. So
/// could a folder on the way that is one, on either side.
fn copy(from: &Path, to: &Path, source: &Path, target: &Path) -> std::io::Result<usize> {
    let wrong = |why: &str| std::io::Error::other(why.to_string());
    if !from.canonicalize()?.starts_with(source.canonicalize()?) {
        return Err(wrong("the source leads out of the run's folder"));
    }
    let kind = from.symlink_metadata()?;
    if kind.is_symlink() {
        return Ok(0);
    }
    let folder = if kind.is_dir() { Some(to) } else { to.parent() };
    if let Some(folder) = folder {
        // The first part that exists says where the rest will be made.
        let there = folder.ancestors().find(|one| one.exists());
        let there = there.ok_or_else(|| wrong("the target is nowhere"))?;
        if !there.canonicalize()?.starts_with(target.canonicalize()?) {
            return Err(wrong("the target leads out of the folder you allowed"));
        }
        std::fs::create_dir_all(folder)?;
    }
    if kind.is_dir() {
        let mut count = 0;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            if !is_git(&entry.file_name()) {
                count += copy(&entry.path(), &to.join(entry.file_name()), source, target)?;
            }
        }
        return Ok(count);
    }
    if to.symlink_metadata().is_ok_and(|old| old.is_symlink()) {
        return Err(wrong("the target is a link"));
    }
    std::fs::copy(from, to).map(|_| 1)
}
