#!/usr/bin/env python3
"""agent_dashboard — local lifecycle UI for the issue-agent daemon.

Thin HTTP server: GET /  -> single-file dark dashboard (inline HTML/JS, no
CDN, auto-refresh every 5s); GET /api/lifecycle -> JSON built by
agent_dashboard_core (pure logic lives there for testability; ALL file
I/O lives HERE).

python3.9+ / standard library only. Binds 127.0.0.1 ONLY — a --bind
argument for anything else refuses with exit code 2.

    python3 scripts/agent_dashboard.py [--port 8321] [--bind 127.0.0.1]
        [--ledger <path>] [--logs-dir <dir>] [--daemon-log <path>]
        [--daemon-dir <dir>]

Env overrides (lower precedence than CLI flags): AGENT_DASHBOARD_PORT,
AGENT_DASHBOARD_BIND, AGENT_DASHBOARD_LEDGER, AGENT_DASHBOARD_LOGS_DIR,
AGENT_DASHBOARD_DAEMON_LOG, AGENT_DASHBOARD_DAEMON_DIR (also accepts
ISSUE_AGENT_DIR for the daemon home).
"""

import argparse
import glob
import json
import os
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import agent_dashboard_core as core  # noqa: E402

DEFAULT_PORT = 8321
LOOPBACK_HOSTS = ("", "127.0.0.1", "localhost", "::ffff:127.0.0.1")
READ_TAIL_BYTES = 2 * 1024 * 1024  # per-source read cap (daemon logs rotate at 5 MiB)
# Tab icon: the spiral coil from docs/assets (128px derivation of spiral-logo.png,
# resolved relative to THIS script so the server runs from any cwd).
FAVICON_PATH = os.path.join(
    os.path.dirname(os.path.dirname(os.path.abspath(__file__))),
    "docs", "assets", "favicon.png")
_favicon_cache = None

PAGE = """<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<title>issue-agent · lifecycle</title>
<link rel="icon" type="image/png" href="/favicon.png">
<link rel="apple-touch-icon" href="/favicon.png">
<meta name="viewport" content="width=device-width, initial-scale=1">
<style>
:root{--bg:#0d1117;--panel:#161b22;--line:#21262d;--txt:#c9d1d9;--dim:#8b949e;
--ok:#3fb950;--bad:#f85149;--warn:#d29922;--acc:#58a6ff;--mono:ui-monospace,Menlo,monospace}
*{box-sizing:border-box}body{margin:0;background:var(--bg);color:var(--txt);
font:13px/1.45 -apple-system,system-ui,sans-serif;padding:16px}
h1{font-size:15px;margin:0 0 2px}.sub{color:var(--dim);font-size:11px;margin-bottom:14px}
h2{font-size:12px;text-transform:uppercase;letter-spacing:.08em;color:var(--dim);
margin:18px 0 6px}
table{border-collapse:collapse;width:100%}
th{font-size:11px;color:var(--dim);text-align:left;padding:4px 8px;border-bottom:1px solid var(--line)}
td{padding:5px 8px;border-bottom:1px solid var(--line);vertical-align:top}
code{font-family:var(--mono);font-size:11px;color:var(--acc)}
.pill{display:inline-block;padding:1px 8px;border-radius:9px;font-size:11px}
.ok{background:rgba(63,185,80,.15);color:var(--ok)}
.bad{background:rgba(248,81,73,.15);color:var(--bad)}
.warn{background:rgba(210,153,34,.15);color:var(--warn)}
.dim{color:var(--dim)} .panel{background:var(--panel);border:1px solid var(--line);
border-radius:8px;padding:10px 6px}
#refreshed{color:var(--dim);font-size:10px}
.warnbar{border:1px solid var(--warn);border-radius:8px;padding:6px 10px;margin-bottom:10px;color:var(--warn)}
a{color:var(--acc);text-decoration:none}
timeline{font-size:11px}
</style></head><body>
<h1>issue-agent — lifecycle</h1>
<div class="sub">local · loopback 127.0.0.1 only · refreshes every 5s · <span id="refreshed">—</span></div>
<div id="warnbar"></div>
<h2>In-flight runs</h2><div class="panel" id="inflight"></div>
<h2>Queue</h2><div class="panel" id="queue"></div>
<h2>Recent runs (25)</h2><div class="panel" id="runs"></div>
<h2>Stream health</h2><div class="panel" id="stream"></div>
<h2>Daemon</h2><div class="panel" id="daemon"></div>
<div class="sub" id="sources" style="margin-top:16px"></div>
<script>
const esc=s=>(s==null)?'':String(s).replace(/[&<>"']/g,c=>({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;}[c]));
const fmtS=s=>s==null?'—':(s<90?s+'s':(s<5400?(s/60).toFixed(1)+'m':(s/3600).toFixed(1)+'h'));
const shortIso=s=>s?esc(String(s).replace('T',' ').slice(0,19)):'—';
function pill(cls,txt){return '<span class="pill '+cls+'">'+esc(txt)+'</span>';}
function runPill(r){if(r.status)return pill(r.status==='success'?'ok':(r.status==='failed'?'bad':'warn'),r.status);
if(r.in_flight)return pill('ok','in-flight');
if(r.flagged)return pill('warn',r.flagged);
return pill('warn','unknown');}
function timeline(r){const parts=[];
if(r.seen_iso)parts.push('seen '+shortIso(r.seen_iso));
if(r.queued_iso)parts.push('queued'+(r.queue_position!=null?' #'+esc(r.queue_position):'')+' '+shortIso(r.queued_iso));
if(r.started_iso)parts.push('<b>started</b> '+shortIso(r.started_iso));
(r.model_retries||[]).forEach(m=>parts.push('retry '+esc(m.model||'?')+' exit '+esc(m.exit_code)));
(r.exits||[]).forEach(x=>parts.push('agent_exit '+shortIso(x.ts)+' code '+esc(x.exit_code)));
if(r.finished_iso)parts.push('<b>finished</b> '+shortIso(r.finished_iso)+' '+fmtS(r.duration_s));
const models=(r.models||[]).join(' → ');
if(models)parts.push('<span class="dim">chain '+esc(models)+'</span>');
if(!parts.length)parts.push('<span class="dim">(no timeline)</span>');
return parts.join(' → ');}
function runRow(r,live){const el=live?r.elapsed_s:(r.duration_s!=null?r.duration_s:r.exit_duration_s);
return '<tr><td>'+runPill(r)+'</td><td>#'+esc(r.issue)+'</td><td class="dim">'+
esc(String(r.repo||'').split('/')[1]||r.repo||'—')+'</td>'+
'<td>'+esc(r.event||'')+'/'+esc(r.action||'')+'</td><td>'+esc(r.run_id==null?'—':r.run_id)+'</td>'+
'<td>'+shortIso(r.started_iso)+'</td><td>'+(live?'<span class="dim">elapsed '+fmtS(el)+'</span>':fmtS(el))+'</td>'+
'<td><code>'+esc((r.log||'').split('/').pop()||'')+'</code></td></tr>';}
const TH='<tr><th>status</th><th>issue</th><th>repo</th><th>event</th><th>run</th><th>started</th><th>duration</th><th>transcript</th></tr>';
async function poll(){try{const res=await fetch('/api/lifecycle',{cache:'no-store'});
if(!res.ok)throw new Error('HTTP '+res.status);
const d=await res.json();render(d);}catch(e){document.getElementById('refreshed').textContent='fetch failed: '+e;}}
function render(d){
document.getElementById('refreshed').textContent='updated '+shortIso(d.generated_ts)+
' · parse_errors='+esc(d.parse_errors);
const bars=[];
if(d.error)bars.push('<div class="warnbar">⚠ lifecycle build failed: '+esc(d.error)+'</div>');
if(d.parse_errors>0)bars.push('<div class="warnbar">⚠ '+esc(d.parse_errors)+
' malformed daemon-log lines were skipped (parse_errors>0)</div>');
const s=d.stream||{};
if(s.health==='down')bars.push('<div class="warnbar">⚠ smee stream down — gap '+(fmtS(s.gap_s))+
(s.last_error?' (last error '+shortIso(s.last_error)+')':'')+'</div>');
document.getElementById('warnbar').innerHTML=bars.join('');
const inf=document.getElementById('inflight');
if(!d.in_flight.length)inf.innerHTML='<span class="dim">idle — no agent running</span>';
else inf.innerHTML='<table>'+TH+d.in_flight.map(r=>runRow(r,true)).join('')+'</table>';
const q=document.getElementById('queue');
if(!d.queue.length)q.innerHTML='<span class="dim">empty</span>';
else q.innerHTML='<table><tr><th>pos (qsize)</th><th>issue</th><th>event/action</th><th>repo</th><th>queued at</th><th>wait</th></tr>'+
d.queue.map(qe=>'<tr><td>#'+esc(qe.position)+'</td><td>#'+esc(qe.issue)+'</td><td>'+
esc(qe.event||'')+'/'+esc(qe.action||'')+'</td><td class="dim">'+
esc(String(qe.repo||'').split('/')[1]||'')+'</td><td>'+shortIso(qe.ts)+
(qe.stale?' <span class="pill warn">stale (daemon restarted)</span>':'')+'</td><td>'+fmtS(qe.elapsed_s)+'</td></tr>').join('')+'</table>'+
((d.queue_drops||[]).length?'<div class="dim" style="padding:6px 8px 0">recent queue_full_drop events: '+
esc(d.queue_drops.length)+'</div>':'');
const rr=document.getElementById('runs');
if(!d.recent_runs.length)rr.innerHTML='<span class="dim">no runs recorded (empty or missing daemon log + ledger)</span>';
else{rows='';d.recent_runs.forEach(r=>{rows+=runRow(r,false)+
'<tr><td colspan="8" class="dim" style="font-size:11px">'+timeline(r)+'</td></tr>';});
rr.innerHTML='<table>'+TH+rows+'</table>';}
const st=document.getElementById('stream');
st.innerHTML='<table><tr><th>health</th><th>last open</th><th>last error</th><th>gap</th><th>last ready</th><th>reconnects</th></tr>'+
'<tr><td>'+(s.health==='down'?pill('bad','down'):(s.health==='up'?pill('ok','up'):pill('warn',s.health||'no-data')))+'</td>'+
'<td>'+shortIso(s.last_open)+'</td><td>'+(s.last_error?shortIso(s.last_error)+' <span class="bad">'+esc((s.last_error_detail||{}).error||'')+'</span>':'<span class="dim">—</span>')+
'</td><td>'+fmtS(s.gap_s)+(s.missed_window?' <span class="dim">'+esc(s.missed_window)+'</span>':'')+
'</td><td>'+shortIso(s.last_ready)+'</td><td>'+esc(s.reconnects==null?'—':s.reconnects)+'</td></tr></table>';
const dd=d.daemon;const dm=document.getElementById('daemon');
if(!dd)dm.innerHTML='<span class="dim">no `started` line found (empty or missing daemon log)</span>';
else{dm.innerHTML='<table><tr><th>PID</th><th>version</th><th>model chain</th><th>uptime</th><th>started</th><th>watched repos</th></tr>'+
'<tr><td>'+esc(dd.pid)+'</td><td>'+esc(dd.version)+'</td><td><code>'+esc((dd.model_chain||[]).join(' → '))+'</code></td>'+
'<td>'+fmtS(dd.uptime_s)+'</td><td>'+shortIso(dd.started_iso)+'</td><td>'+esc(dd.repos==null?'—':dd.repos)+'</td></tr></table>';}
const ls=(d.ledger_sources||[]).map(x=>'<code>'+esc(x.path)+'</code>'+(x.used?' <span class="pill ok">used</span>':(x.exists?'':' <span class="dim">missing</span>'))).join(' · ');
const lgs=(d.log_sources||[]).map((x,i)=>'file '+i+': '+esc(x.lines_parsed)+' lines, '+esc(x.parse_errors)+' malformed').join(' · ');
document.getElementById('sources').innerHTML='ledger: '+(ls||'<span class="dim">none discovered</span>')+
' <span class="dim">| ledger runs recorded: '+esc((d.ledger_stats||{}).runs_recorded==null?'—':d.ledger_stats.runs_recorded)+'</span><br>'+
'daemon log: '+(lgs||'<span class="dim">none discovered</span>')+
' <span class="dim">| loopback-only local tool; no deployment target</span>';
document.title='issue-agent · '+(d.in_flight.length?d.in_flight.length+' in flight':'idle');}
poll();setInterval(poll,5000);
</script></body></html>
"""


def resolve_bind(host):
    """Map a requested bind host to the loopback address.

    Refuses anything non-loopback with SystemExit(2) — this tool is a
    single-user, local view of files that may contain private repo
    content; it never exposes a network listener.
    """
    h = (host or "").strip().lower()
    if h in LOOPBACK_HOSTS:
        return "127.0.0.1"
    sys.stderr.write(
        "agent_dashboard: refusing non-loopback bind %r — this dashboard is "
        "local-only (use 127.0.0.1 / localhost)\n" % (host,))
    raise SystemExit(2)


# --------------------------------------------------------------------------
# Source discovery + reading (the I/O layer)
# --------------------------------------------------------------------------

def _first_existing(paths):
    for p in paths:
        if p and os.path.isfile(p):
            return p
    return None


def discover_sources(options):
    """Resolve the daemon-log texts and ledger candidates from options.

    Returns (log_paths, ledger_sources) where ledger_sources is a list of
    {path, exists, used} dicts (used = the parsed ledger).
    """
    daemon_dir = options.get("daemon_dir") or _find_daemon_home(options)
    log_paths = []
    if options.get("daemon_log"):
        log_paths = [options["daemon_log"]]
    elif options.get("logs_dir"):
        candidates = sorted(
            glob.glob(os.path.join(options["logs_dir"], "daemon.jsonl*")) +
            glob.glob(os.path.join(options["logs_dir"], "daemon*.jsonl*")))
        log_paths = [c for c in candidates if os.path.isfile(c)]
        launchd = os.path.join(options["logs_dir"], "launchd.out.log")
        if os.path.isfile(launchd):
            log_paths.append(launchd)  # stdout mirror; byte-dupes are deduped
    elif daemon_dir:
        logs_dir = os.path.join(daemon_dir, "logs")
        log_paths = [p for p in (
            os.path.join(logs_dir, "daemon.jsonl"),
            os.path.join(logs_dir, "daemon.jsonl.1"),
        ) if os.path.isfile(p)]
        launchd = os.path.join(logs_dir, "launchd.out.log")
        if os.path.isfile(launchd):
            log_paths.append(launchd)

    # ledger: state/ledger.json is the daemon-truth path (Ledger(LEDGER_PATH));
    # auto-discovery adds ledger*.json candidates under the daemon home.
    explicit = options.get("ledger")
    candidates = []
    if explicit:
        candidates = [explicit]
    elif daemon_dir:
        candidates = [os.path.join(daemon_dir, "state", "ledger.json")]
        hits = sorted(glob.glob(os.path.join(daemon_dir, "ledger*.json")) +
                      glob.glob(os.path.join(daemon_dir, "*", "ledger*.json")) +
                      glob.glob(os.path.join(daemon_dir, "*", "*", "ledger*.json")))
        candidates += [h for h in hits if not h.endswith(".tmp")]
    seen_candidates = sorted(set(candidates))
    ledger_path = _first_existing(seen_candidates)
    ledger_sources = [{
        "path": p, "exists": os.path.isfile(p),
        "used": bool(ledger_path and p == ledger_path),
    } for p in seen_candidates]
    return log_paths, ledger_sources


def _find_daemon_home(options):
    for cand in (options.get("daemon_dir_hint"),
                 os.environ.get("ISSUE_AGENT_DIR"),
                 os.path.expanduser("~/repositories/issue-agent"),
                 os.path.expanduser("~/issue-agent")):
        if cand and os.path.isdir(cand):
            return cand
    return None


def read_text_tail(path, max_bytes=READ_TAIL_BYTES):
    """Last <= max_bytes of a text file, first (partial) line dropped when
    a seek happened. Missing/unreadable -> '' (never raises)."""
    if not path or not os.path.isfile(path):
        return ""
    try:
        size = os.path.getsize(path)
        with open(path, "rb") as f:
            if size > max_bytes:
                f.seek(size - max_bytes)
                f.readline()  # drop the partial line at the seek point
            data = f.read(max_bytes)
        return data.decode("utf-8", "replace")
    except OSError:
        return ""


def load_options(argv=None, env=None):
    """CLI flags > env overrides > defaults. Returns an options dict."""
    env = dict(os.environ if env is None else env)
    ap = argparse.ArgumentParser(
        description="local loopback lifecycle dashboard for the issue-agent daemon")
    ap.add_argument("--port", type=int,
                    default=int(env.get("AGENT_DASHBOARD_PORT") or DEFAULT_PORT))
    ap.add_argument("--bind", default=env.get("AGENT_DASHBOARD_BIND") or "")
    ap.add_argument("--ledger", default=env.get("AGENT_DASHBOARD_LEDGER") or "")
    ap.add_argument("--logs-dir", dest="logs_dir",
                    default=env.get("AGENT_DASHBOARD_LOGS_DIR") or "")
    ap.add_argument("--daemon-log", dest="daemon_log",
                    default=env.get("AGENT_DASHBOARD_DAEMON_LOG") or "")
    ap.add_argument("--daemon-dir", dest="daemon_dir",
                    default=env.get("AGENT_DASHBOARD_DAEMON_DIR")
                    or env.get("ISSUE_AGENT_DIR") or "")
    args = ap.parse_args(argv)
    return {
        "port": args.port,
        "bind": args.bind,
        "ledger": args.ledger,
        "logs_dir": args.logs_dir,
        "daemon_log": args.daemon_log,
        "daemon_dir": args.daemon_dir,
        "daemon_dir_hint": args.daemon_dir,
    }


def collect_payload(options):
    """Read every source on disk and build the lifecycle payload (server
    layer: all I/O happens here; the pure core only sees data)."""
    log_paths, ledger_sources = discover_sources(options)
    texts = [read_text_tail(p) for p in log_paths]
    ledger_data = _load_json_file(ledger_path_from(ledger_sources))
    payload = core.build_lifecycle(
        texts, ledger_data, now=time.time(), ledger_sources=ledger_sources)
    payload["log_paths"] = log_paths
    _enrich_run_log_stats(payload, options)
    return payload


def ledger_path_from(ledger_sources):
    for src in ledger_sources:
        if src.get("used") and src.get("exists"):
            return src["path"]
    return None


def _load_json_file(path):
    if not path:
        return {}
    try:
        with open(path, "r") as f:
            data = json.load(f)
        return data if isinstance(data, dict) else {}
    except (OSError, ValueError):
        return {}


def _enrich_run_log_stats(payload, options):
    """Attach transcripts/{size,mtime} info by basename (stat = I/O)."""
    runs_dir = options.get("logs_dir") or None
    if not runs_dir:
        daemon_dir = options.get("daemon_dir") or _find_daemon_home(options)
        runs_dir = os.path.join(daemon_dir, "logs", "runs") if daemon_dir else None
    stats = {}
    try:
        if runs_dir and os.path.isdir(runs_dir):
            for name in os.listdir(runs_dir):
                if name.endswith(".log"):
                    try:
                        st = os.stat(os.path.join(runs_dir, name))
                        stats[name] = {"size": st.st_size, "mtime": st.st_mtime}
                    except OSError:
                        continue
    except OSError:
        stats = {}
    if not stats:
        return
    for run in payload.get("recent_runs", []) + payload.get("in_flight", []):
        base = os.path.basename(run.get("log") or "")
        if base in stats:
            run["log_size"] = stats[base]["size"]
            run["log_mtime_iso"] = core.iso(stats[base]["mtime"])


# --------------------------------------------------------------------------
# HTTP surface
# --------------------------------------------------------------------------

def favicon_bytes():
    """Cached favicon bytes (empty when the asset is absent — route 404s, never crashes)."""
    global _favicon_cache
    if _favicon_cache is None:
        try:
            with open(FAVICON_PATH, "rb") as fh:
                _favicon_cache = fh.read()
        except OSError:
            _favicon_cache = b""
    return _favicon_cache


class AgentDashboard(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True

    def __init__(self, address, options):
        bind = resolve_bind(address[0])  # refuses foreign binds (exit 2)
        self.options = dict(options)
        self.options["bind"] = bind
        ThreadingHTTPServer.__init__(self, (bind, address[1]), Handler)


class Handler(BaseHTTPRequestHandler):
    server_version = "agent-dashboard/1.0"

    def log_message(self, fmt, *args):  # keep local console quiet
        pass

    def _send(self, code, body, ctype):
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        try:
            self.wfile.write(body)
        except (BrokenPipeError, ConnectionResetError):
            pass

    def do_GET(self):
        path = self.path.split("?", 1)[0]
        try:
            if path in ("/", "/index.html"):
                self._send(200, PAGE.encode("utf-8"),
                           "text/html; charset=utf-8")
            elif path in ("/favicon.png", "/favicon.ico"):
                body = favicon_bytes()
                if body:
                    self._send(200, body, "image/png")
                else:
                    self._send(404, b"favicon not found",
                               "text/plain; charset=utf-8")
            elif path == "/api/lifecycle":
                try:
                    payload = collect_payload(self.server.options)
                except Exception as e:  # never crash the server
                    payload = {
                        "generated_ts": core.iso(time.time()),
                        "in_flight": [], "assignments": {}, "queue": [],
                        "queue_drops": [], "recent_runs": [],
                        "stream": {"health": "no-data", "last_open": None,
                                   "last_error": None, "gap_s": None},
                        "daemon": None, "ledger_stats": {},
                        "ledger_sources": [], "log_sources": [],
                        "parse_errors": -1,
                        "error": repr(e)[:200],
                    }
                self._send(200, json.dumps(payload, default=str)
                           .encode("utf-8"),
                           "application/json; charset=utf-8")
            else:
                self._send(404, b'{"error":"not_found"}',
                           "application/json; charset=utf-8")
        except Exception as e:
            try:
                self._send(500, json.dumps({"error": repr(e)[:200]}).encode(),
                           "application/json; charset=utf-8")
            except Exception:
                pass


def main(argv=None):
    options = load_options(argv)
    httpd = AgentDashboard((options["bind"], options["port"]), options)
    port = httpd.server_address[1]
    print("agent_dashboard: http://127.0.0.1:%d/  (loopback only)" % port,
          flush=True)
    try:
        httpd.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        httpd.server_close()


if __name__ == "__main__":
    main()
