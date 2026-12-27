# ADR-0004: The factory line is a file, and the canvas is a view of it

- **Status:** Accepted with the owner's canvas programme (2026-12-26, issue #4000).
- **Amends:** ADR-0001 D9 (what the factory definition holds).

## Decision

1. **`spiral.factory.yaml`, at the root of a project's repository, is the line.** The canvas
   draws it and changes it. It keeps no second copy and no positions of its own: a block's
   place on the canvas is its place in the file.
2. **An edit changes text, never rewrites it.** `spiral_core::factory_line::edit` touches only
   the lines a change is about, so comments, order and spacing stay. It then reads its own
   result and hands it back only when it says exactly what was asked. A file it cannot change
   safely is refused, and the YAML editor stays open for it.
3. **One table of blocks.** The palette, the checks and the published schema
   (`schemas/spiral.factory.v1.json`) come from `factory_line::blocks`. A connector's
   manifest (`connectors/manifests/*.toml`) adds the blocks only it has, and the word by which
   a line names it as a code home or an issue source. A block of a manifest does its work and
   the line goes on: only Spiral's own blocks choose where a run goes.
4. **Loops need a limit.** Any circle of arrows needs `limits` with `rounds`, and `tokens` or
   `minutes`, on the step or for the file. Without them the file does not pass.
5. **Conditions ask about evidence.** A question names a fact Spiral proves or a value a step
   recorded. No model is asked, so the same evidence gives the same way out.
6. **No secret values.** `secrets` takes `scope:` names. Text that looks like a token fails
   the check, in comments too, and the message never repeats it. A chat webhook address counts
   as one: whoever has it can post.

7. **`requires` and `on` are waits; `after` is a way in.** A step runs once a way leads to it
   and every wait has ended. Ways that part meet again with `after`, or with a join that waits
   for `any`. A line in which some run would wait for good does not pass: the check plays the
   runs that lead to each wait, with every way out and every failure that has an `on-error`.
   After a failure the line itself stops; only what the failure leads to must go on. A step
   that undoes another may be called as soon as that one is done. The check tries every way out
   once (of a switch, `otherwise` and its first 61 cases) and then up to 500 mixes for one
   step. It can miss a rare one, so the engine must still end a wait that nothing can answer.

`factory/factory.toml` stays as it is. It says how this machine runs agents; the line says how
a project ships.

## How a run goes on

`factory_line::engine` reads the run's events and says what to do next. It keeps no state, so a
restart goes on where the run was.

- **A step that comes round again starts a new round.** What was proven since its last round
  counts no more. New code also clears what was proven from outside, such as `ci-green`.
- **What an old round brings late counts no more.** Once a step has started again, the work, the
  questions and the failures of its last round lead nowhere. Only a merge or a release that
  ends late still counts as done, since it cannot be taken back. New code also ends a waiver.
- **Limits are checked on the way back.** At the last round, or with the tokens or minutes
  spent, the step that would go back fails instead.
- **A fact nobody has told is asked for**, not taken as "no". A wait without a time of its own
  ends after a day, and one that nothing in the line can answer ends at once.
- **A failure without an `on-error`** stops the line. Work under way ends, then each `undo` runs,
  last step first, also that of the step that failed.
- **Merge, release and `local.git` cannot be taken back.** Steps before them are not undone. A step
  that fails after them is tried three more times, 30 seconds, 1 and 2 minutes apart.
- **The Done gate** counts a criterion when someone other than the writer of the code proved it,
  or when a named person waived it with a reason. A criterion proven false sends the run back to
  the coding step with what is missing, if the file has `limits` and nothing is merged yet.
  Otherwise the run waits a day for proof or a waiver.
- **For each** runs another line once for each recorded item, at most `at-most`, side by side up
  to `together`.

## How a run does its work

`spiral factory line run` starts a run; its folder under `lines` in the Spiral home holds the file
it runs, what happened, its worktree and the agents' logs. One program drives a run at a time.
Others add a person's word to its events, and the driver takes it up.

- **A delivery is one run.** The id comes from the project, the line and the delivery, so the
  same one twice changes nothing.
- **Agents get no connector's key.** Spiral pushes, opens the pull request, merges and posts
  itself, and tells the trace the connector, the scope and the action.
- **Work done twice comes out once.** Pull requests, merges and releases are looked up first. A
  message or comment leaves a mark before it goes; if the run is cut off in between, the step
  fails and says to look, rather than send it again.
- **A reviewer's verdict is one line of JSON.** Without it the step fails. One that approves
  with remarks asks for changes, and one that changed files does not count.
- **The merge asks for the reviewed commit.** It refuses a draft, a branch that moved, and a run
  in which a reviewer still asks for changes or read older code, also where the file forgot to
  ask.
- **Documentation after the merge** goes out as a second pull request, for a person to merge.
- **A gate that is red fails its step**; `on-error` may send the run back, and the coding agent
  then gets the names of the failed checks.
- **Lines that run lines** take them from `.spiral/lines/<name>.yaml`, five deep at most.

## Blocks on this computer, and for any service

- **A program here is allowed, not signed in to.** Shell, local tests, Docker, folders, the
  project's own checkout and MCP servers have a card on the Connectors page like any service: a
  person allows each, for the projects they choose, and a step without it is blocked.
- **A command runs as the file writes it.** What other steps recorded never goes into a command, an
  image or a path. Into JSON it goes after the JSON was read, so words stay words.
- **A command's changes are dropped** unless the step says `changes: keep`. A container sees the
  run's folder only, and no network unless the step says so. It has the folder alone:
  other steps wait. A repository it makes in there is removed and its work dropped, as git would run
  what that names. Until that went well no step gets the folder, and a person can read why;
  on Linux, files that a container made as root can need that person's hand. A store without a
  `.git`, such as cargo's `git/db`, counts as a repository, too. What git ignores stays, so a
  build's store lives on: a later command may run what a container left there. A container keeps
  an honest command tidy; it does not make an image you do not trust safe.
- **`gate.tests` proves `tests-green`**, as Spiral runs the tests on the commit that goes out.
- **A line works without a remote**: `local.git` merges the reviewed commit into the project's own
  checkout when that is clean and on the right branch, and tags it.
- **REST and webhooks go to one address**, the one a person connected. A webhook carries
  `X-Spiral-Signature`, and the key itself never leaves.
- **MCP servers stand in `mcp.toml`** in the Spiral home, never in a repository. Spiral calls one
  tool with the input in the file and gives the server no other key.

## How a line starts by itself

`spiral factory line watch` stays and starts the lines of the projects a person turned on with
`watch on`. `watches.json` in the Spiral home holds each trigger's mode, health and what it knows.

- **An issue is one run of a line**, however Spiral heard of it. A webhook only makes the next
  look come at once, so webhook, look and the look after a sleep agree on what is new.
- **What was there before starts nothing.** The first look only learns what is open.
- **Only people of the project start work.** An issue needs the trigger's `label`, which only they
  can give; on GitHub one without a label counts when its author is an owner, member or
  collaborator. Another source without a `label` is refused, and its health says so.
- **A webhook of GitHub or GitLab starts a run only for events its members cause**, such as a push or
  a release, and only those end a `flow.wait`. Issue, comment and pull request events can be
  anyone's, so a line may not name them.
  Its id is not signed, so the message itself tells two apart.
- **Four runs work at once.** Those that wait for a person, a time or a proof do not count.
- **Looks are rare while nothing changes.** From every minute to every five, with the service's
  ETag so an unchanged list costs nothing there; up to an hour while it refuses. Where webhooks
  come, a look every ten minutes finds what they missed.
- **Webhooks come in on this computer only**, `127.0.0.1:47148`, at an address of the project's own,
  signed with a secret from the keychain. A public service needs a tunnel or a relay in front.
- **A schedule goes by this computer's clock.** Of the times it slept through, within a day, only
  the newest is made up for.

## How a service is connected

`spiral connect` and the Connectors tab share one way in. A manifest's `[auth]` part names the
service's addresses, how it signs a person in, and what shows that a key works; `[needs]` names
the scopes each block needs there.

- **The key stands in the system's keychain only**, and passes over a pipe, so no file, log,
  trace or process list holds it. `connections.json` in the Spiral home holds the account, the
  scopes granted and the projects that may use them.
- **Sign-in uses no app secret**: a code to type (GitHub) or the browser coming back to
  `http://localhost:47147/connected` with PKCE (GitLab, Slack, Linear). Spiral's client id for
  each service stands in `apps.toml` in the Spiral home, as `github = "<id>"`, and for a host of
  one's own as `"gitlab@git.example.com" = "<id>"`. Without one, and for Jira, a person makes a
  key and hands it over on stdin.
- **A key is tried before it is kept**, changed for the next one shortly before it ends, and
  marked expired once the service refuses it.
- **A step without its scope is blocked, not failed.** It says what it lacks: connect,
  reconnect, allow in this project, or grant the scope. Intake scopes, which let Spiral learn of
  work, stand apart from those a step works with.
- **A key goes to its own service only**: a request names a path, never a host, and no redirect
  is followed.

A service may hold a key to less or more than the scopes named here: a key made by hand carries
what its maker chose. Spiral then keeps to the granted scopes itself.

## How the trace names a step

Every step leaves proof under the id it has in the file. Spans keep schema version 1; four
entries join their `attrs`:

| Entry | Holds |
| --- | --- |
| `line` | the line's `name` |
| `line_hash` | first 12 hex of the file's SHA-256, so proof points at the file that ran |
| `step` | the step's `id` |
| `round` | which time round, from 1; a loop repeats a step without mixing its proof |

A connector's action adds `connector` and `scope`, never the credential. A renamed step is a
new step to the trace: older spans keep the id they ran under, and `line_hash` finds the file
that explains it. A step's state on the canvas is read from the newest span with its `step`
and the running `line_hash`; the canvas stores none.

Span ids are made from their content, so the engine puts `step` and `round` in it: a restart
finds the span it wrote and does not run the step twice (ADR-0001 D3).

## Not decided

- A standard for exchanging lines with other factories (Phase 4 spike).
- YAML 1.1 readers take the bare keys `on`, `yes` and `no` as true and false. Spiral reads
  them as words, as YAML 1.2 does. Other tools must read the file as YAML 1.2.
