# ADR-0005: Spiral and the Open Factory Spec

- **Status:** Proposed. A spike for issue #3999; nothing is built.
- **Read:** [the specification](https://github.com/warpdotdev/open-factory-spec), v0.2.0, on
  2026-12-27. v0.1 came on 9 December, v0.2.0 on the 14th, and it changed again on the 18th, so it
  still moves.

## What it is

Warp's open format for a software factory: a folder with `factory.yaml` (name, repositories,
secrets by name, a `blueprint` of stages), `workers/<name>/worker.md` (an agent and its prompt) and
`automations/<name>/automation.md` (what starts it). A foreman agent drives the stages. Its schema
refuses unknown keys, except those that begin with `x-`. Since v0.2.0 a worker may name `hooks`:
programs that allow or deny an action. One that is `strict` denies when it fails, and an allow never
overrides a denial. Which events they hear is each runtime's to say.

## How the two meet

| Spiral | Open Factory Spec | Goes over |
|---|---|---|
| `agent.*` step with `instructions` | stage with `worker` and `prompt` | both ways |
| next step, `after`, `then` | `to` | both ways |
| `flow.approval` | a gate a person answers | both ways, without the time limit |
| `flow.sub-line` | nested scope | both ways; its steps get new names, as a stage's name must be the only one in the whole blueprint |
| `secrets: [scope:...]` | `secrets`, names only | the names |
| `trigger: schedule` | automation, `cron` in UTC | both ways, but Spiral goes by the local clock: where the clocks change, one UTC hour is wrong for half the year |
| `trigger: issue`, `webhook` | automation, names set by each runtime | per runtime |
| condition on evidence | `when`, in prose, that the worker judges | **out only, as words** |
| `limits`, retries | nothing | **lost** |
| `flow.parallel`, `flow.join`, `flow.for-each` | nothing | **lost** |
| `requires`, `done.criteria` | reaching `end` | **lost** |
| gates and connector actions that Spiral does itself | a prompt that asks an agent to | **out only, as words** |

A strict hook is the nearest thing to a gate that code decides. It guards one action of a worker and
does not say where the line goes next, so it could carry a gate only in a runtime that knows
Spiral's hooks.

The last five are what Spiral stands for: routes follow evidence and never a model's word, loops
end, and a run is done when its criteria are proven. A factory brought over from the other format
has none of that, and Spiral cannot guess it.

## Proposal

1. **Export first, one way.** `spiral factory line export --ofs <folder>` writes the folder and puts
   the whole line under `x-spiral`, so that Spiral can read its own export without loss. It lists
   what the other format cannot say, and refuses nothing silently.
2. **Import only as a draft.** Stages, prompts, approvals and schedules become steps. Each `when`
   becomes a comment on a condition with no question in it, which the check refuses to run until a
   person writes one. `limits` are asked for wherever there is a circle.
3. **Not now:** wait until the format has stood still for one version. `spiral.factory.yaml` stays
   the truth either way.

## Not checked

No file was run through the format's own schemas or through Warp. The table comes from reading.
