#!/usr/bin/env bash
# release_test.sh - the script tests of scripts/release.sh and scripts/deliver.sh.
#
# A fake `gh` answers from a small JSON state, with the real release_gate.sh, so no test
# touches the network. Covered: the next preview number, a commit already out, a lost race
# for a number, proving an unproven master (and following it when it moves), red CI, the
# choice of the preview to promote, promotion by name, the stable number, nothing to
# release; and for delivery: moving forward only, and the rollback of a bad install.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/bin" "$work/scripts"
export PATH="$work/bin:$PATH" FAKE_STATE="$work/state.json" RELEASE_POLL_SECONDS=0
cp "$ROOT/scripts/release.sh" "$ROOT/scripts/release_gate.sh" "$work/scripts/"

fail() { echo "FAIL: $1" >&2; [ ! -f "$work/out" ] || sed 's/^/  | /' "$work/out" >&2; exit 1; }

cat > "$work/bin/gh" <<'PY'
#!/usr/bin/env python3
import datetime, json, os, re, subprocess, sys

path = os.environ["FAKE_STATE"]
state = json.load(open(path))
args = sys.argv[1:]
now = datetime.datetime.now(datetime.timezone.utc)
stamp = lambda t: t.strftime("%Y-%m-%dT%H:%M:%SZ")


def save():
    json.dump(state, open(path, "w"))


def flag(*names):
    return next((args[i + 1] for i, a in enumerate(args) if a in names), None)


def sha_of(ref):
    return next((r["sha"] for r in state["releases"] if r["tag"] == ref), ref)


if args[0] == "api":
    url = next(a for a in args[1:] if a.startswith("repos/"))
    sub, _, query = url.split("/", 3)[3].partition("?")
    q = dict(p.split("=", 1) for p in query.split("&") if p)
    if sub == "commits/master":
        out = {"sha": state["commits"][-1]}
    elif sub == "git/matching-refs/tags/v":
        out = [{"ref": "refs/tags/" + r["tag"], "object": {"sha": r["sha"]}} for r in state["releases"]]
    elif sub == "releases":
        out = [{"tag_name": r["tag"], "prerelease": "-preview." in r["tag"], "draft": False,
                "assets": [{}] * r.get("assets", 2),
                "published_at": stamp(now - datetime.timedelta(hours=r.get("age", 0)))}
               for r in state["releases"]]
    elif sub == "actions/workflows/ci.yml/runs":
        out = {"workflow_runs": [r for r in state["runs"]
               if q["event"] == "workflow_dispatch" and q.get("head_sha", r["head_sha"]) == r["head_sha"]]}
    elif sub.startswith("actions/runs/"):
        out = next(r for r in state["runs"] if str(r["id"]) == sub.split("/")[2])
    elif re.fullmatch(r"commits/[0-9a-f]{40}/pulls", sub):
        out = []
    elif sub.startswith("commits/"):
        out = {"sha": sha_of(sub.split("/")[1])}
    elif sub.startswith("compare/"):
        a, b = (state["commits"].index(sha_of(x)) for x in sub[8:].split("..."))
        out = {"ahead_by": max(b - a, 0), "behind_by": max(a - b, 0)}
    else:
        sys.exit("fake gh: no answer for " + sub)
    sys.exit(subprocess.run(["jq", "-r", flag("--jq", "-q")], input=json.dumps(out), text=True).returncode)
elif args[:2] == ["workflow", "run"]:
    if state.pop("moves", None):
        state["commits"].append("e" * 40)
    state["runs"].insert(0, {"id": 900 + len(state["runs"]), "head_sha": state["commits"][-1],
                             "status": "queued", "conclusion": None, "created_at": stamp(now)})
    save()
elif args[:2] == ["run", "watch"]:
    run = next(r for r in state["runs"] if str(r["id"]) == args[2])
    run.update(status="completed", conclusion=state.get("ci", "success"))
    save()
    sys.exit(run["conclusion"] != "success")
elif args[:2] == ["release", "create"]:
    if state.pop("race", None):
        state["releases"].append({"tag": args[2], "sha": state["commits"][0]})
        save()
    if any(r["tag"] == args[2] for r in state["releases"]):
        sys.exit("tag already exists")
    assert ("--prerelease" in args) == ("-preview." in args[2])
    state["releases"].append({"tag": args[2], "sha": flag("--target")})
    state["notes_from"] = flag("--notes-start-tag")
    save()
else:
    sys.exit("fake gh: unexpected " + " ".join(args))
PY
chmod +x "$work/bin/gh"

month="v$(date -u +%Y).$((10#$(date -u +%m)))"
A=$(printf 'a%.0s' {1..40}); B=$(printf 'b%.0s' {1..40}); C=$(printf 'c%.0s' {1..40}); E=$(printf 'e%.0s' {1..40})
green() { printf '{"id":%s,"head_sha":"%s","status":"completed","conclusion":"success","created_at":"2020-01-01T00:00:00Z"}' "$1" "$2"; }
state() { # state <releases> <runs> [more fields]
  printf '{"commits":["%s","%s","%s"],"releases":[%s],"runs":[%s]%s}' "$A" "$B" "$C" "$1" "$2" "${3:+,$3}" > "$FAKE_STATE"
}
rel() { printf '{"tag":"%s","sha":"%s","age":%s,"assets":%s}' "$1" "$2" "${3:-0}" "${4:-2}"; }
run() { # run <expected exit> <args...>
  local want="$1" code=0; shift
  : > "$work/gh_output"
  GITHUB_OUTPUT="$work/gh_output" bash "$work/scripts/release.sh" "$@" > "$work/out" 2>&1 || code=$?
  [ "$code" = "$want" ] || fail "release.sh $*: expected exit $want, got $code"
}
said() { grep -qF -- "$1" "$work/out" || fail "expected the output to say: $1"; }
released() { # released <tag> <sha>
  [ "$(jq -r '.releases[-1] | .tag + " " + .sha' "$FAKE_STATE")" = "$1 $2" ] || fail "expected $1 at $2 to be released"
}
count() { [ "$(jq '.releases | length' "$FAKE_STATE")" = "$1" ] || fail "expected $1 releases"; }

# -- previews --
state "$(rel "$month.9" "$A")" "$(green 1 "$C")"
run 0 preview; released "$month.10-preview.1" "$C"
run 0 preview; said "already out as $month.10-preview.1"; count 2

state "$(rel "$month.10-preview.9" "$A"),$(rel "$month.10-preview.10" "$B"),$(rel "$month.9" "$A")" "$(green 1 "$C")"
run 0 preview; released "$month.10-preview.11" "$C"

state "$(rel v2020.1.7 "$A")" "$(green 1 "$C")"
run 0 preview; released "$month.1-preview.1" "$C"

state "" "$(green 1 "$C")" '"race":true'
run 0 preview; released "$month.1-preview.2" "$C"

state "" ""
run 0 preview; said "waiting for full ci"; released "$month.1-preview.1" "$C"

state "" "" '"moves":true'
run 0 preview; released "$month.1-preview.1" "$E"

state "" "" '"ci":"failure"'
run 1 preview; count 0

# -- stable --
proven="$(green 1 "$A"),$(green 2 "$B"),$(green 3 "$C")"
state "$(rel "$month.4" "$A" 200),$(rel "$month.5-preview.1" "$A" 100),$(rel "$month.5-preview.2" "$B" 60),$(rel "$month.5-preview.3" "$C" 5)" "$proven"
run 0 stable; released "$month.5" "$B"
grep -qx "tag=$month.5" "$work/gh_output" || fail "the tag is not in GITHUB_OUTPUT"
[ "$(jq -r .notes_from "$FAKE_STATE")" = "$month.4" ] || fail "the notes do not start at the last stable release"
run 0 stable; said "nothing newer than $month.5"; count 5
run 0 stable "$month.5-preview.3"; released "$month.6" "$C"
run 0 stable "$month.5-preview.1"; said "nothing to release"; count 6

# a preview whose build failed has no files, and is passed over
state "$(rel "$month.1-preview.1" "$A" 100),$(rel "$month.1-preview.2" "$B" 60 0)" "$proven"
run 0 stable; released "$month.1" "$A"

state "$(rel "$month.1-preview.1" "$C" 47)" "$proven"
run 0 stable; said "no preview is two days old"; count 1

state "$(rel "$month.1-preview.1" "$C" 60)" ""
run 1 stable; count 1

run 1 stable "$month.1-preview.7"; said "there is no preview"
for bad in "" "v1.2.3" "stable v1.2.3" "preview now" "stable a b"; do
  # shellcheck disable=SC2086
  run 2 $bad
done
echo "ok: release.sh"

# -- delivery --
rm -f "$work/out"
cp "$ROOT/scripts/deliver.sh" "$work/scripts/"
cat > "$work/scripts/install.sh" <<'S'
#!/usr/bin/env bash
while [ $# -gt 0 ]; do case "$1" in --tag) tag="$2" ;; --home) home="$2" ;; esac; shift 2; done
mkdir -p "$home/current/bin"
printf '#!/bin/sh\necho %s\n' "${FAKE_VERSION:-${tag#v}}" > "$home/current/bin/spiral"
chmod +x "$home/current/bin/spiral"
S
printf '#!/usr/bin/env bash\ntouch "$2/rolled-back"\n' > "$work/scripts/rollback.sh"

export SPIRAL_HOME="$work/home" GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.com GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.com
git init -q --bare "$work/origin.git"
git init -q "$work/repo"
cd "$work/repo"
git remote add origin "$work/origin.git"
git commit -q --allow-empty -m one; one="$(git rev-parse HEAD)"
git commit -q --allow-empty -m two; two="$(git rev-parse HEAD)"
git commit -q --allow-empty -m three; three="$(git rev-parse HEAD)"
deliver() { bash "$work/scripts/deliver.sh" "$@" > "$work/out" 2>&1; }
live() { # live <version> <sha>
  [ "$("$SPIRAL_HOME/current/bin/spiral")" = "$1" ] || fail "expected $1 to be live"
  [ "$(git ls-remote origin refs/tags/deployed | cut -f1)" = "$2" ] || fail "expected deployed at $2"
}

deliver v1.0.1-preview.2 "$two" || fail "the first delivery failed"
live 1.0.1-preview.2 "$two"
deliver v1.0.1-preview.1 "$one" || fail "an older preview must be left out quietly"
live 1.0.1-preview.2 "$two"
if FAKE_VERSION=9.9.9 deliver v1.0.1-preview.3 "$three"; then fail "a wrong version must fail the delivery"; fi
[ -e "$SPIRAL_HOME/rolled-back" ] || fail "a bad install was not rolled back"
[ "$(git ls-remote origin refs/tags/deployed | cut -f1)" = "$two" ] || fail "a failed delivery moved the deployed tag"
deliver v1.0.1-preview.4 "$three" || fail "the next delivery failed"
live 1.0.1-preview.4 "$three"
echo "ok: deliver.sh"
