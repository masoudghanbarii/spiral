//! spiral_cli::page — the single-file dashboard (inline HTML/JS,
//! no CDN, auto-refreshed: the active-run poll runs fast while the fleet
//! works and backs off exponentially while idle, issue #260).

pub const PAGE: &str = r#"""
<!doctype html>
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
.card{background:var(--bg);border:1px solid var(--line);border-radius:6px;
padding:5px 6px;margin:3px 2px;font-size:11px}
.lens{cursor:pointer}
.lens:hover{color:var(--acc)}
#refreshed{color:var(--dim);font-size:10px}
button.lens{cursor:pointer;background:none;border:none;color:var(--acc);font:inherit;font-size:11px;padding:0}
[aria-selected="true"]{outline:1px solid var(--acc)}
.warnbar{border:1px solid var(--warn);border-radius:8px;padding:6px 10px;margin-bottom:10px;color:var(--warn)}
a{color:var(--acc);text-decoration:none}
button.rbtn{cursor:pointer;background:var(--panel);color:var(--acc);border:1px solid var(--line);
border-radius:4px;font-size:11px;padding:1px 8px}
button.rbtn:disabled{cursor:not-allowed;color:var(--dim);opacity:.55}
timeline{font-size:11px}
</style></head><body>
<h1>issue-agent — lifecycle</h1>
<div class="sub">local · loopback 127.0.0.1 only · 5s while runs are active, backoff while idle · <span id="refreshed" aria-live="polite">—</span></div>
<div id="warnbar"></div>
<div class="sub" id="nav" style="margin-bottom:10px">
<a href='#/runs' id="navRuns"><b>runs</b></a> · <a href='#/credentials' id="navCredentials"><b>credentials</b></a>
</div>
<div id="pageRuns">
<h2>In-flight runs</h2><div class="panel" id="inflight"></div>
<h2>Queue</h2><div class="panel" id="queue"></div>
<h2>Work items</h2><div class="panel" id="workitems"></div>
<div id="retryAlert" role="alert" aria-live="assertive"></div>
<div id="archiveAlert" role="alert" aria-live="assertive"></div>
<h2>Pipeline board</h2><div class="panel" id="board"></div>
<h2>Archived work items</h2><div class="panel" id="archived"></div>
<h2>Pipelines</h2><div class="panel" id="pipelines"></div>
<div id="stageBox" class="panel" style="display:none;margin-top:6px" role="dialog" aria-modal="true"
aria-labelledby="stageTitle" aria-describedby="stageMeta" tabindex="-1">
<div><b id="stageTitle"></b> <span class="dim" id="stageMeta"></span>
<select id="stageStatus" aria-label="stage status filter"><option value="">all</option><option value="in_flight">in flight</option><option value="success">success</option><option value="interrupted">interrupted</option><option value="split">split</option><option value="no_change_needed">no change needed</option><option value="checkpoint">paused for input</option><option value="failed">failed</option></select>
<input id="stageFilter" placeholder="filter item or run" style="margin-left:4px" aria-label="filter the stage history by item or run" aria-describedby="stageError">
<span id="stageError" role="alert" style="margin-left:4px"></span>
<button id="stageClose" type="button" class="lens">✕ close</button></div>
<div id="stageRows" style="margin-top:4px"></div>
<button id="stageMore" type="button" class="lens" style="display:none;margin-top:4px">load more…</button></div>
<div id="failLogBox" class="panel" style="display:none;margin-top:6px" role="dialog" aria-modal="true"
aria-labelledby="failLogTitle" aria-describedby="failLogMeta" tabindex="-1">
<div><b id="failLogTitle"></b> <span class="dim" id="failLogMeta"></span>
<button id="failLogClose" type="button" class="lens">✕ close</button></div>
<div id="failLogWarn" role="alert" style="margin-top:4px"></div>
<div id="failLogBody" style="margin-top:4px"></div>
<button id="failLogOlder" type="button" class="lens" style="display:none;margin-top:4px">older lines…</button></div>
<h2>Run scorecards</h2><div class="panel" id="scorecards"></div>
<h2>Factory metrics</h2><div class="panel" id="metrics"></div>
<h2>Recent runs (25)</h2><div class="panel" id="runs"></div>
<h2>Stream health</h2><div class="panel" id="stream"></div>
<h2>Daemon</h2><div class="panel" id="daemon"></div>
</div>
<div id="pageCredentials" style="display:none">
<h2>Provider credentials</h2><div class="panel" id="credRows"></div>
<h2>Add credential</h2>
<div class="panel" id="credAdd">
<input id="credMember" placeholder="member (the account the key belongs to)">
<input id="credProvider" placeholder="provider (openai, anthropic, …)">
<input id="credSecret" type="password" placeholder="API key — sent once, sealed at rest, never shown again">
<button class="rbtn" id="credAddBtn" type="button">add credential</button>
<span class="dim" id="credMsg"></span>
</div>
<div class="dim" style="padding:4px 0">rotate seals a new version (old leases keep working);
delete removes the at-rest record. every op is audited as a credential.* span in the trace store.</div>
</div>
<div class="sub" id="sources" style="margin-top:16px"></div>
<script>
const esc=s=>(s==null)?'':String(s).replace(/[&<>"']/g,c=>({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;}[c]));
const fmtS=s=>s==null?'—':(s<90?s+'s':(s<5400?(s/60).toFixed(1)+'m':(s/3600).toFixed(1)+'h'));
const shortIso=s=>s?esc(String(s).replace('T',' ').slice(0,19)):'—';
function pill(cls,txt){return '<span class="pill '+cls+'">'+esc(txt)+'</span>';}
// The run pill of the in-flight/queue tables (issue #217): ok=success,
// bad=failed, warn=the non-failure stops (`interrupted`, `split`,
// `no_change_needed`) — visibly distinct from a failure, like the
// stage drawer's runStatusPill.
function runPill(r){if(r.status)return pill(r.status==='success'?'ok':(r.status==='failed'?'bad':'warn'),r.status);
if(r.in_flight)return pill('ok','in-flight');
if(r.flagged)return pill('warn',r.flagged);
return pill('warn','unknown');}
// The run-type badge (issue #289): keyed off the dedicated `run_type`
// field ONLY — never the command id, and never the automation/event/action
// display label, so two runs that share a command id still render their
// own origin. An unrecognised value renders no badge, never a wrong one.
const RUN_TYPE_LABELS={schedule:'Scheduled',manual:'Manual',retry:'Retry',fallback:'Fallback'};
function runTypeLabel(r){return RUN_TYPE_LABELS[String(r.run_type||'').toLowerCase()]||'';}
function timeline(r){const parts=[];
const rt=runTypeLabel(r);if(rt)parts.push(pill('',rt));
if(r.seen_iso)parts.push('seen '+shortIso(r.seen_iso));
if(r.queued_iso)parts.push('queued'+(r.queue_position!=null?' #'+esc(r.queue_position):'')+' '+shortIso(r.queued_iso));
if(r.started_iso)parts.push('<b>started</b> '+shortIso(r.started_iso));
(r.model_retries||[]).forEach(m=>parts.push('retry '+esc(m.model||'?')+' exit '+esc(m.exit_code)));
// The quota wait's own pill (issue #158): the pause the walk ended on,
// named by its token and its window — visibly apart from a model retry.
(r.quota_retries||[]).forEach(w=>parts.push('quota '+esc(w.token||'?')+' waited '+esc(w.wait_seconds!=null?w.wait_seconds+'s':'?')));
(r.exits||[]).forEach(x=>parts.push('agent_exit '+shortIso(x.ts)+' code '+esc(x.exit_code)
 +(x.effort?' effort '+esc(x.effort):'')+(x.advisor?' advisor '+esc(x.advisor):'')));
if(r.finished_iso)parts.push('<b>finished</b> '+shortIso(r.finished_iso)+' '+fmtS(r.duration_s)
 +(r.effort||r.advisor?' <span class="dim">'+(r.effort?'effort '+esc(r.effort):'')
 +(r.effort&&r.advisor?' ':'')+(r.advisor?'advisor '+esc(r.advisor):'')+'</span>':''));
const models=(r.models||[]).join(' → ');
if(models)parts.push('<span class="dim">chain '+esc(models)+'</span>');
if(!parts.length)parts.push('<span class="dim">(no timeline)</span>');
return parts.join(' → ');}
// The display label (issue #117): a custom automation's own name when
// the run's metadata carries one, else the event/action it came in by.
// The column key (`stage`) stays separate — it names the board column
// this row is placed in and is never the label, never a substring match.
function runLabel(r){if(r.automation!=null&&String(r.automation).trim()!=='')return String(r.automation);
if(r.event||r.action)return (r.event||'—')+'/'+(r.action||'—');return '—';}
function transcriptCell(r,live){const name=(r.log||'').split('/').pop()||'';
if(live)return '<code>'+esc(name)+'</code>';
if(r.snapshot==='pending')return '<span class="dim" title="archived snapshot landing">archiving…</span>';
if(r.snapshot==='unavailable')return '<span class="dim">—</span>';
return '<code>'+esc(name)+'</code>';}
function runDetail(r){const name=(r.log||'').split('/').pop()||'';
if(r.snapshot==='pending')return '⏳ summary pending — the withheld transcript shows once the archived snapshot is consumed.';
if(r.snapshot==='unavailable')return 'No archived summary for this run — its snapshot never landed.';
if(r.snapshot==='complete')return '<code>'+esc(name)+'</code>'+
(r.stage!=null?' <span class="dim">column '+esc(r.stage)+'</span>':'');
return '';}
function runRow(r,live){const el=r.total_run_s!=null?r.total_run_s:(r.duration_s!=null?r.duration_s:r.exit_duration_s);
const phases=(r.queue_s!=null&&r.execution_s!=null)?'queue '+fmtS(r.queue_s)+' · execution '+fmtS(r.execution_s)+(r.wait_s?' · wait '+fmtS(r.wait_s):''):'';
return '<tr tabindex="0" data-row="1" aria-label="run of #'+esc(r.issue)+'"><td>'+runPill(r)+'</td><td>#'+esc(r.issue)+'</td><td class="dim">'+
esc(String(r.repo||'').split('/')[1]||r.repo||'—')+'</td>'+
'<td>'+esc(runLabel(r))+'</td><td>'+esc(r.run_id==null?'—':r.run_id)+'</td>'+
'<td class="dim">'+esc(r.agent||'—')+(r.turn!=null?' <span class="pill">turn '+esc(r.turn)+'</span>':'')+'</td>'+
'<td>'+shortIso(r.started_iso)+'</td><td title="'+esc((phases?'total run time — '+phases:'').trim())+'">'+(live?'<span class="dim">total '+fmtS(el)+'</span>':fmtS(el))+'</td>'+
'<td>'+transcriptCell(r,live)+'</td></tr>';}
const TH='<tr><th>status</th><th>issue</th><th>repo</th><th>event</th><th>run</th><th>agent</th><th>started</th><th>total run time</th><th>transcript</th></tr>';
async function poll(){try{const res=await fetch('/api/lifecycle',{cache:'no-store'});
// The not-found verdict (issue #289): a 404 is an answer, not a
// fault — the terminal state comes back immediately, the backoff
// schedule is never entered, and no further poll is scheduled.
if(res.status===404){terminalNotFound('HTTP 404 — the lifecycle source is gone');return;}
if(!res.ok)throw new Error('HTTP '+res.status);
const d=await res.json();render(d);
// The active-run poll's cadence (issue #260): runs in flight or queued
// read fast at POLL_FAST_MS; an idle board doubles its interval up to
// POLL_MAX_MS, so a dashboard left open alone does not cost the trace
// store a fixed 5-second read every five seconds of the day. A failed
// read returns to the fast cadence so a transient fault cannot hide a
// run that just started.
pollDelayMs=((d.in_flight&&d.in_flight.length)||(d.queue&&d.queue.length))?POLL_FAST_MS:Math.min(pollDelayMs*2,POLL_MAX_MS);
document.getElementById('refreshed').textContent+=' · poll '+fmtS(pollDelayMs/1000);}
catch(e){document.getElementById('refreshed').textContent='fetch failed: '+e;pollDelayMs=POLL_FAST_MS;}
finally{schedulePoll();}}
// The not-found indication (issue #289): the terminal 404 renders
// once — an honest, alert-role statement that the run detail source is
// gone — and the poll loop ends; a retried 404 is a parked view that
// says nothing new on any retry. The controller itself stops
// rescheduling once the verdict is terminal.
function terminalNotFound(reason){pollTerminal=true;
document.getElementById('warnbar').innerHTML=
'<div id="notFound" class="warnbar" role="alert">⚠ run detail source unavailable ('+esc(String(reason))+') — not found; not retrying</div>';}
// The backoff controller: one timer, armed each read with the last read's
// verdict — and at least POLL_FAST_MS — re-arms itself until the page is
// closed or the poll met a terminal answer. `poll()` reads once;
// `schedulePoll()` reads forever.
const POLL_FAST_MS=5000;
const POLL_MAX_MS=48000;
let pollDelayMs=POLL_FAST_MS;
let pollTimer=null;
let pollTerminal=false;
function schedulePoll(){if(!pollTerminal&&!pollTimer)pollTimer=setTimeout(function(){pollTimer=null;poll();},pollDelayMs);}
function render(d){
document.getElementById('refreshed').textContent='updated '+shortIso(d.generated_ts)+
' · parse_errors='+esc(d.parse_errors);
const bars=[];
if(d.error)bars.push('<div class="warnbar" role="alert">⚠ lifecycle build failed: '+esc(d.error)+'</div>');
if(d.parse_errors>0)bars.push('<div class="warnbar" role="alert">⚠ '+esc(d.parse_errors)+
' malformed daemon-log lines were skipped (parse_errors>0)</div>');
const s=d.stream||{};
if(s.health==='down')bars.push('<div class="warnbar" role="alert">⚠ smee stream down — gap '+(fmtS(s.gap_s))+
(s.last_error?' (last error '+shortIso(s.last_error)+')':'')+'</div>');
document.getElementById('warnbar').innerHTML=bars.join('');
const inf=document.getElementById('inflight');
if(!d.in_flight.length)inf.innerHTML='<span class="dim">idle — no agent running</span>';
else inf.innerHTML='<table>'+TH+d.in_flight.map(r=>runRow(r,true)).join('')+'</table>';
const q=document.getElementById('queue');
if(!d.queue.length)q.innerHTML='<span class="dim">empty</span>';
else q.innerHTML='<table><tr><th>pos (qsize)</th><th>issue</th><th>event/action</th><th>repo</th><th>agent</th><th>queued at</th><th>wait</th></tr>'+
d.queue.map(qe=>'<tr><td>#'+esc(qe.position)+'</td><td>#'+esc(qe.issue)+'</td><td>'+
esc(qe.event||'')+'/'+esc(qe.action||'')+'</td><td class="dim">'+
esc(String(qe.repo||'').split('/')[1]||'')+'</td><td class="dim">'+esc(qe.agent||'—')+(qe.turn!=null?' <span class="pill">turn '+esc(qe.turn)+'</span>':'')+'</td><td>'+shortIso(qe.ts)+
(qe.stale?' <span class="pill warn">stale (daemon restarted)</span>':'')+'</td><td>'+fmtS(qe.elapsed_s)+'</td></tr>').join('')+'</table>'+
((d.queue_drops||[]).length?'<div class="dim" style="padding:6px 8px 0">recent queue_full_drop events: '+
esc(d.queue_drops.length)+'</div>':'');
const rr=document.getElementById('runs');
if(!d.recent_runs.length)rr.innerHTML='<span class="dim">no runs recorded (empty or missing daemon log + ledger)</span>';
else{rows='';d.recent_runs.forEach(r=>{const det=runDetail(r);
rows+=runRow(r,false)+
'<tr><td colspan="8" class="dim" style="font-size:11px">'+
(det?'<details class="runacc"><summary style="cursor:pointer">'+timeline(r)+'</summary>'+det+'</details>':timeline(r))+
'</td></tr>';});
rr.innerHTML='<table>'+TH+rows+'</table>';}
const st=document.getElementById('stream');
st.innerHTML='<table><tr><th>health</th><th>last open</th><th>last error</th><th>gap</th><th>last ready</th><th>reconnects</th></tr>'+
'<tr><td>'+(s.health==='down'?pill('bad','down'):(s.health==='up'?pill('ok','up'):pill('warn',s.health||'no-data')))+'</td>'+
'<td>'+shortIso(s.last_open)+'</td><td>'+(s.last_error?shortIso(s.last_error)+' <span class="bad">'+esc(((s.last_error_detail||{}).message)||(s.last_error_detail||{}).error||'')+(s.last_error_detail&&s.last_error_detail.class?' '+pill('warn',s.last_error_detail.class):'')+'</span>':'<span class="dim">—</span>')+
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
// The work-item state pill: bad = the failure states, ok = the
// moving/success states, warn = everything waiting or needing the
// operator — the non-failure stops included (issue #217):
// `interrupted` needs the operator, `partial` waits for the rest of
// its work; neither ever reads as `failed`.
function itemStatePill(s){if(!s)return pill('dim','—');
// An archived item (issue #189) is deliberately shelved, not warning:
// the muted pill, the same hush the archived board paints.
if(s==='archived')return pill('dim','archived');
const cls=(s==='failed'||s==='rolled_back')?'bad':((s==='building'||s==='verifying'||s==='released'||s==='live'||s==='answered')?'ok':'warn');
return pill(cls,esc(String(s).replace('_',' ')));}
// The fast-path intent pill (issue #169): an item the intake resolved
// without a run — a health-check ping, an informational question —
// shows the intent that got it there, visibly a no-build answer next
// to its `answered` state. Every other item renders exactly as before.
function intentPill(it){if(!it||it.intent!=='health_check'&&it.intent!=='informational')return '';
return pill('ok','fast path · '+esc(String(it.intent).replace('_',' ')));}
// The task-to-run provenance (issue #113): the automation that executed
// the creating run and a copyable `run N` reference, one cell in the
// source panel. Nothing stamped renders the neutral placeholder — a
// task with no provenance looks exactly as it did before.
function sourceCell(it){const parts=[];
if(it.created_by_automation)parts.push(pill('warn',it.created_by_automation));
if(it.created_by_run!=null)parts.push('<code>run '+esc(it.created_by_run)+'</code>');
return parts.length?parts.join(' '):'<span class="dim">—</span>';}
// The retry action (issue #115): re-queue a failed run from the
// dashboard. One button per work item row, enabled only while the item's
// state is `failed` and the server reports a retry allowed; a submitted
// retry shows "restarting…" until the new attempt links (and the state
// fold moves the item out of failed), a refused one shows the server's
// message and restores the button. The permission gate is the serve
// surface itself: the endpoint is loopback-only (127.0.0.1), the same
// boundary every mutating `spiral` command uses, so the button only
// reaches a dashboard the operator is running on their own machine.
let retryBusy=null;
function retryCell(it){const r=it.retry||{};
 if(retryBusy===it.item)return pill('warn','retrying…');
 if(r.pending)return pill('warn','restarting…');
 if(it.state!=='failed')return '<span class="dim">—</span>';
 return '<button type="button" class="rbtn" data-item="'+esc(it.item)+'"'+
 (r.allowed===false?' disabled':'')+
 ' title="'+esc(r.allowed===false?'retry unavailable: '+String(r.reason||'').replace(/_/g,' '):'retry the last failed run')+
 '">retry</button>';}
// The retry refusal message renders into the #retryAlert region
// (role="alert", aria-live="assertive") so a screen reader announces it;
// the native dialog stays for sighted operators (issue #236).
function retryAlert(msg){document.getElementById('retryAlert').innerHTML=
 '<div class="warnbar" role="alert">retry: '+esc(String(msg))+'</div>';}
async function retryItem(item){if(retryBusy)return;
 if(!confirm('retry the last failed run of '+item+'?'))return;
 retryBusy=item;pollItems();
 try{const res=await fetch('/api/runs/'+encodeURIComponent(item)+'/retry',
  {method:'POST',headers:{'Content-Type':'application/json'},body:'{}'});
  const data=await res.json().catch(function(){return null;});
  if(!res.ok){const msg=(data&&(data.message||data.error))||('HTTP '+res.status);
   retryAlert('refused ('+res.status+'): '+msg);}
 }catch(e){retryAlert('failed: '+e);}
 finally{retryBusy=null;pollItems();}}
function initRetryEvents(){const el=document.getElementById('workitems');
 el.addEventListener('click',function(e){const t=e.target;const btn=t&&t.closest?t.closest('button.rbtn'):null;
 if(btn&&btn.hasAttribute('data-faillog'))return; // the failure-log viewer's own button (issue #193)
 if(btn&&!btn.hasAttribute('data-archive')&&!btn.hasAttribute('data-restore'))retryItem(btn.getAttribute('data-item'));});}
// The archive/restore actions (issue #189): shelve a work item out of
// the active boards — the archive carries the confirmation the API
// requires (the endpoint refuses anything else), the restore brings the
// item back to its pre-archive state. A refused action shows the
// server's message and restores the button; the dispatch listens on the
// document so the buttons work from the table and the archived board.
let archiveBusy=null;
function archiveAlert(msg){document.getElementById('archiveAlert').innerHTML=
 '<div class="warnbar" role="alert">archive: '+esc(String(msg))+'</div>';}
function restoreBtn(it){return '<button type="button" class="rbtn" data-restore="'+esc(it.item)+
 '" title="restore: back to the state it held at the archive moment">restore</button>';}
function archiveCell(it){return it.archived===true||it.state==='archived'
 ?restoreBtn(it)
 :'<button type="button" class="rbtn" data-archive="'+esc(it.item)+
  '" title="archive: out of the active boards, timeline stays readable, restorable">archive</button>';}
async function postArchiveAction(item,verb,body){if(archiveBusy)return;archiveBusy=item;pollItems();
 try{const res=await fetch('/api/items/'+encodeURIComponent(item)+'/'+verb,
  {method:'POST',headers:{'Content-Type':'application/json'},body:body});
  const data=await res.json().catch(function(){return null;});
  if(!res.ok){const msg=(data&&(data.message||data.error))||('HTTP '+res.status);
   archiveAlert(verb+' refused ('+res.status+'): '+msg);}
 }catch(e){archiveAlert(verb+' failed: '+e);}
 finally{archiveBusy=null;pollItems();}}
function archiveItem(item){if(!confirm('archive '+item+'? it leaves the active boards and can be restored'))return;
 postArchiveAction(item,'archive','{"confirm":true}');}
function restoreItem(item){postArchiveAction(item,'restore','{}');}
function initArchiveEvents(){document.addEventListener('click',function(e){
 const btn=e.target&&e.target.closest?e.target.closest('button.rbtn'):null;if(!btn)return;
 if(btn.hasAttribute('data-archive'))archiveItem(btn.getAttribute('data-archive'));
 else if(btn.hasAttribute('data-restore'))restoreItem(btn.getAttribute('data-restore'));});}
// The archived board (issue #189): the put-away work items, one table —
// item, the muted pill, the archive moment's last activity and the
// restore button. An archived item is never deleted and never edited:
// the trace store stays append-only, the timeline stays readable, and
// the restore is one click (the document-level listener above serves
// these buttons the same as the work-items table's). Rendered from the
// same payload the board reads, so one poll keeps both honest.
function renderArchived(items){const el=document.getElementById('archived');
const archived=(items||[]).filter(function(it){return it.archived===true||it.state==='archived';});
if(!archived.length){el.innerHTML='<span class="dim">nothing archived — a work item put away with its restore button waits here</span>';return;}
rows='';archived.forEach(function(it){rows+='<tr tabindex="0" data-row="1"><td><code>'+esc(it.item)+
 '</code></td><td>'+itemStatePill(it.state)+'</td><td class="dim">'+esc(shortIso(it.last_ts))+
 '</td><td>'+restoreBtn(it)+'</td></tr>';});
el.innerHTML='<table><tr><th>item</th><th>state</th><th>last activity</th><th>restore</th></tr>'+rows+'</table>';}
function renderItems(d){const el=document.getElementById('workitems');
const items=d.items||[];
if(!items.length){el.innerHTML='<span class="dim">no work items in the trace store yet (run `spiral ingest`)</span>';return;}
rows='';items.forEach(it=>{const diag=it.failure_log?'<button type="button" class="rbtn" data-faillog="'+esc(it.item)+'" title="diagnose in page: the run log '+esc(it.failure_log)+'">failure log</button>':'';
rows+='<tr tabindex="0" data-row="1"><td><code>'+esc(it.item)+'</code></td><td>'+itemStatePill(it.state)+(intentPill(it)?' '+intentPill(it):'')+(diag?' '+diag:'')+
'</td><td>'+sourceCell(it)+'</td><td>'+esc(it.owner||'—')+'</td><td class="dim">'+esc(it.agent||'—')+'</td><td>'+esc((it.runs||[]).length)+'</td><td>'+esc(it.retries||0)+'</td><td title="'+esc((it.action_ambiguous?('ambiguous '+it.action_ambiguous+' · '):'')+'action failures '+(it.action_failures||0))+'">'+esc(it.action_failures||0)+'</td><td>'+shortIso(it.last_ts)+'</td><td>'+retryCell(it)+'</td><td>'+archiveCell(it)+'</td></tr>';});
el.innerHTML='<table><tr><th>item</th><th>state</th><th>source</th><th>owner</th><th>agent</th><th>runs</th><th>retries</th><th>action failures</th><th>last activity</th><th>retry</th><th>archive</th></tr>'+rows+'</table>'+
'<div class="dim" style="padding:6px 8px 0">trace store parse_errors: '+esc(d.parse_errors==null?'—':d.parse_errors)+'</div>';
renderBoard(d);}
const BOARD=['intake','plan','build','verify','merge','release','deploy','failed','improve'];
const STATE_TO_STAGE={seen:'intake',queued:'plan',building:'build',verifying:'verify',review_pending:'verify',merged:'merge',released:'release',live:'deploy',failed:'failed',parked:'failed',rolled_back:'failed',closed:'improve',answered:'improve'};
const STAGE_DEBOUNCE_MS=300;
function debounce(fn,ms){let timer=null;return function(){clearTimeout(timer);const self=this,args=arguments;timer=setTimeout(function(){fn.apply(self,args);},ms);};}
// The run-status pill (issue #217): ok = success, bad = failed, warn =
// everything else — deliberately the non-failure stops' class:
// `interrupted` (a timeout or signal kill), `split` and
// `no_change_needed` (the agent's own stop marks) render warn, visibly
// distinct from a failure's bad. `in flight` stays warn too.
function runStatusPill(s){const cls=s==='success'?'ok':(s==='failed'?'bad':'warn');return pill(cls,esc(s==null?'in flight':String(s).replace('_',' ')));}
function stageRunRow(r){return '<div class="card" tabindex="0" data-row="1">'+runStatusPill(r.status)+' <b>run '+esc(r.run)+'</b>'+
(r.item?' <code>'+esc(r.item)+'</code>':'')+' <span class="dim">'+shortIso(r.first_ts)+' → '+
shortIso(r.last_ts)+' · '+esc(r.touches)+' span(s) · kind '+esc(r.last_kind||'')+
' · chain '+(r.chain&&r.chain.length?esc(r.chain.join(', ')):'—')+
(r.chain_truncated?' <span class="warn">… truncated</span>':'')+'</span></div>';}
const stageState={stage:null,status:'',filter:'',cursor:null,items:[]};
function stageParams(reset){const p=['stage='+encodeURIComponent(stageState.stage)];
if(stageState.status)p.push('status='+encodeURIComponent(stageState.status));
if(stageState.filter)p.push('filter='+encodeURIComponent(stageState.filter));
if(stageState.cursor&&!reset)p.push('cursor='+encodeURIComponent(stageState.cursor));
return p.join('&');}
async function loadStage(reset){if(!stageState.stage)return;
try{const res=await fetch('/api/stage_history?'+stageParams(reset),{cache:'no-store'});
if(!res.ok)throw new Error('HTTP '+res.status);const d=await res.json();
if(reset)stageState.items=[];
stageState.items=stageState.items.concat(d.runs||[]);
stageState.cursor=d.next_cursor||null;renderStage(d);
const err=document.getElementById('stageError');err.textContent='';
document.getElementById('stageFilter').removeAttribute('aria-invalid');}catch(e){
const err=document.getElementById('stageError');
err.textContent='stage history fetch failed: '+esc(String(e));
document.getElementById('stageFilter').setAttribute('aria-invalid','true');}}
function renderStage(d){document.getElementById('stageMeta').textContent=
(d.total==null?'—':d.total)+' run(s)'+(d.parse_errors?', parse_errors='+d.parse_errors:'');
document.getElementById('stageRows').innerHTML=stageState.items.map(stageRunRow).join('')||
'<span class="dim">no runs recorded for this stage (empty trace store?)</span>';
document.getElementById('stageMore').style.display=d.next_cursor?'':'none';}
function openStageDrawer(stage,status){stageState.stage=stage;stageState.status=status||'';
stageState.filter='';stageState.cursor=null;stageState.items=[];
document.getElementById('stageFilter').value='';document.getElementById('stageStatus').value=stageState.status;
document.getElementById('stageTitle').textContent='stage · '+stage;
document.getElementById('stageRows').innerHTML='<span class="dim">loading…</span>';
document.getElementById('stageMore').style.display='none';
const box=document.getElementById('stageBox');
stageLastFocus=document.activeElement;box.style.display='';loadStage(true);
issueFocus(box);}
function issueFocus(box){const target=focusablesIn(box)[0]||box;target.focus();}
function focusablesIn(box){return Array.prototype.slice.call(
 box.querySelectorAll('button,select,input,[tabindex]')).filter(function(el){
 return el.offsetParent!==null&&el.tabIndex>=0&&!el.disabled;});}
function stopStage(){document.getElementById('stageBox').style.display='none';
 stageState.stage=null;stageState.items=[];
 restore();const err=document.getElementById('stageError');
 err.textContent='';document.getElementById('stageFilter').removeAttribute('aria-invalid');}
function restore(){if(stageLastFocus){stageLastFocus.focus();stageLastFocus=null;}}
// The focus trap of the stage drawer (issue #236): while the drawer is
// open, Tab and Shift+Tab cycle within it and Escape dismisses it —
// keyboard focus never reaches the background content.
function stageTrap(ev){const box=document.getElementById('stageBox');
 if(box.style.display==='none')return;
 if(ev.key==='Escape'){stopStage();return;}
 if(ev.key!=='Tab')return;
 const els=focusablesIn(box);if(!els.length)return;
 const first=els[0],last=els[els.length-1];
 if(ev.shiftKey&&document.activeElement===first){ev.preventDefault();last.focus();}
 else if(!ev.shiftKey&&document.activeElement===last){ev.preventDefault();first.focus();}
 else if(!box.contains(document.activeElement)){ev.preventDefault();first.focus();}}
// The in-page failure-log viewer (issue #193): an attention-state
// card's diagnostic, fetched from the same route the JSON API serves
// (`/api/items/{item}/failure-log`) and rendered here — the route's
// terminal-spans slice and the anchored run-log window, names only:
// the page never sees a filesystem path. "older lines…" pages back
// one window through the same route (`?offset=`); a rotated or
// deleted log is announced in the alert region, never silently empty.
let failLogState={item:null,end:null};
let failLogLastWindow=null;
let failLogLastFocus=null;
function failLogSliceRow(sl){const lines=(sl.lines||[]).join('\n');
const title=sl.source==='trace_spans'?'terminal spans (the evidence the fold read)':'run log · '+esc(sl.name||'')
+(sl.size!=null?' <span class="dim">· showing bytes '+esc(sl.offset)+'–'+esc(sl.next_offset)+' of '+esc(sl.size)+'</span>':'');
return '<div class="dim" style="margin-top:6px">'+title+'</div>'+
'<pre style="font-size:11px;max-height:260px;overflow:auto;white-space:pre-wrap;word-break:break-word">'+esc(lines)+'</pre>';}
function renderFailLog(item,d){
 if(item!==failLogState.item)return; // a stale answer for another subject
 document.getElementById('failLogMeta').textContent='state '+(d.state||'—')
  +(d.failure_reason?' · reason '+String(d.failure_reason).replace(/_/g,' '):'')
  +(d.failed_step?' · step '+String(d.failed_step).replace(/_/g,' '):'')
  +(d.truncated?' · older content exists, page back for it':'');
 const warn=document.getElementById('failLogWarn');
 warn.innerHTML=(d.missing||[]).map(m=>'<div class="warnbar" role="alert">⚠ '
  +esc(m.name||'the run log')+' is missing: '+esc(m.reason||'not on the store')+'</div>').join('');
 const slices=(d.log_slices||[]);
 document.getElementById('failLogBody').innerHTML=
  slices.length?slices.map(failLogSliceRow).join(''):'<span class="dim">no slices served — see the alert above</span>';
 failLogLastWindow=slices.find(s => s.source==='run_log')||null;
 document.getElementById('failLogOlder').style.display=(failLogLastWindow&&failLogLastWindow.before)?'':'none';}
async function loadFailLog(){const item=failLogState.item;if(!item)return;
 document.getElementById('failLogBody').innerHTML='<span class="dim">loading…</span>';
 try{const endQ=failLogState.end!=null?'?offset='+failLogState.end:'';
  const res=await fetch('/api/items/'+encodeURIComponent(item)+'/failure-log'+endQ,{cache:'no-store'});
  if(!res.ok)throw new Error('HTTP '+res.status);
  const d=await res.json();renderFailLog(item,d);}
 catch(e){document.getElementById('failLogWarn').innerHTML=
  '<div class="warnbar" role="alert">failure-log fetch failed: '+esc(String(e))+'</div>';
  document.getElementById('failLogBody').textContent='';}}
function openFailLogDrawer(item){
 stopStage(); // one drawer at a time — the stage drawer's trap and this one cannot fight (issue #236 pattern)
 failLogState={item,end:null};failLogLastWindow=null;
 document.getElementById('failLogTitle').textContent='failure log · '+item;
 document.getElementById('failLogMeta').textContent='';
 document.getElementById('failLogWarn').innerHTML='';
 document.getElementById('failLogBody').innerHTML='<span class="dim">loading…</span>';
 document.getElementById('failLogOlder').style.display='none';
 failLogLastFocus=document.activeElement;
 const box=document.getElementById('failLogBox');
 box.style.display='';issueFocus(box);loadFailLog();}
function stopFailLog(){
 document.getElementById('failLogBox').style.display='none';failLogState={item:null,end:null};failLogLastWindow=null;
 if(failLogLastFocus){failLogLastFocus.focus();failLogLastFocus=null;}}
function failLogTrap(ev){const box=document.getElementById('failLogBox');
 if(box.style.display==='none')return;
 if(ev.key==='Escape'){stopFailLog();return;}
 if(ev.key!=='Tab')return;
 const els=focusablesIn(box);if(!els.length)return;
 const first=els[0],last=els[els.length-1];
 if(ev.shiftKey&&document.activeElement===first){ev.preventDefault();last.focus();}
 else if(!ev.shiftKey&&document.activeElement===last){ev.preventDefault();first.focus();}
 else if(!box.contains(document.activeElement)){ev.preventDefault();first.focus();}}
function initFailLogEvents(){
 document.getElementById('failLogClose').addEventListener('click',stopFailLog);
 document.getElementById('failLogOlder').addEventListener('click',function(){
  // The page-back re-asks the same route ending at the shown
  // window's start offset; the route answers the window before it —
  // the full log one window at a time (issue #193).
  const start=failLogLastWindow?failLogLastWindow.offset:null;
  if(start==null)return;
  failLogState={item:failLogState.item,end:start};
  loadFailLog();});
 const box=document.getElementById('failLogBox');
 box.addEventListener('keydown',failLogTrap);
 const el=document.getElementById('workitems');
 el.addEventListener('click',function(e){const t=e.target;const btn=t&&t.closest?t.closest('button[data-faillog]'):null;
  if(btn)openFailLogDrawer(btn.getAttribute('data-faillog'));});}
let stageLastFocus=null;
const stageFilterChanged=debounce(function(){stageState.cursor=null;stageState.items=[];loadStage(true);},STAGE_DEBOUNCE_MS);
// The list keyboard navigation (issue #236): ArrowUp/ArrowDown walk a
// rendered list's focusable rows (roving highlight with aria-selected),
// Home/End jump to the ends; Escape is the drawer's dismissal. Tab keeps
// its browser semantics (the next control), so the lists stay composable
// with the rest of the page's tab order.
const NAV_KEYS={'ArrowDown':1,'ArrowUp':1,'Home':1,'End':1};
function makeListNavigable(id,sel){const el=document.getElementById(id);
 el.addEventListener('keydown',function(ev){if(!NAV_KEYS[ev.key])return;
  const items=Array.prototype.slice.call(el.querySelectorAll(sel));if(!items.length)return;
  let i=items.indexOf(document.activeElement);
  if(ev.key==='ArrowDown')i=i<0?0:Math.min(items.length-1,i+1);
  else if(ev.key==='ArrowUp')i=i<0?0:Math.max(0,i-1);
  else if(ev.key==='Home')i=0;else i=items.length-1;
  ev.preventDefault();
  items.forEach(function(n){n.setAttribute('aria-selected',n===items[i]?'true':'false');});
  items[i].focus();});}
function initStageEvents(){
const input=document.getElementById('stageFilter');
input.addEventListener('input',function(){stageState.filter=input.value.trim();stageFilterChanged();});
const select=document.getElementById('stageStatus');
select.addEventListener('change',function(){stageState.status=select.value;stageState.cursor=null;stageState.items=[];loadStage(true);});
const box=document.getElementById('stageBox');
box.addEventListener('keydown',stageTrap);
document.getElementById('stageClose').addEventListener('click',stopStage);
document.getElementById('stageMore').addEventListener('click',function(){loadStage(false);});
document.getElementById('board').addEventListener('click',function(e){const b=e.target&&e.target.closest?e.target.closest('button.lbtn[data-stage]'):null;
 if(b)openStageDrawer(b.getAttribute('data-stage'),'');});
makeListNavigable('workitems','tr[data-row]');
makeListNavigable('archived','tr[data-row]');
makeListNavigable('stageRows','[data-row]');}
function renderBoard(d){const items=(d.items||[]).filter(it=>!(it.archived===true||it.state==='archived'));
// The archived board (issue #189): an archived item never falls into a
// pipeline column (the unmapped-state fallback would drag it to intake)
// and never vanishes — its own panel below lists it, restore-ready.
renderArchived(d.items);const cols={};
BOARD.forEach(function(stage){cols[stage]=[];});
items.forEach(function(it){cols[STATE_TO_STAGE[String(it.state||'')]||'intake'].push(it);});
let out='<table style="table-layout:fixed"><tr>';
BOARD.forEach(function(stage){const clickable=stage!=='failed';
const count='<span class="dim">'+cols[stage].length+'</span>';
out+=clickable?('<th><button type="button" class="lens lbtn" data-stage="'+stage+
 '" title="open stage history">'+stage+' '+count+'</button></th>')
:('<th>'+stage+' '+count+'</th>');});
out+='</tr></table><table style="table-layout:fixed"><tr>';
BOARD.forEach(function(stage){out+='<td style="vertical-align:top">';
cols[stage].forEach(function(it){var ip=intentPill(it);
out+='<div class="card"><code>'+esc(it.item)+'</code> '+itemStatePill(it.state)+(ip?' '+ip:'')+
'<div class="dim">runs '+esc(it.run_count==null?(it.runs||[]).length:it.run_count)+
(it.latest_run_status==null?'':' · latest '+runStatusPill(it.latest_run_status))+
(it.last_outcome==null?'':' · outcome '+cardOutcomePill(it.last_outcome))+'</div></div>';});
if(!cols[stage].length)out+='<span class="dim">—</span>';
out+='</td>';});
out+='</tr></table><div class="dim" style="padding:4px 8px 0">a stage column header opens that stage\'s run history (issue #103); task cards carry run context</div>';
document.getElementById('board').innerHTML=out;}
async function pollItems(){try{const res=await fetch('/api/workitems',{cache:'no-store'});
if(!res.ok)throw new Error('HTTP '+res.status);
renderItems(await res.json());}catch(e){document.getElementById('workitems').innerHTML=
'<span class="dim">work items fetch failed: '+esc(String(e))+'</span>';}}
// The outcome pill (issue #217): the class comes from the card's own
// `classification` when the API spells one — `failure` bad, `success`
// ok, `non_failure_stop` and `in_progress` warn — falling back to the
// outcome word for payloads older than the classifier. Also takes a
// bare outcome word (the work-item card's `last_outcome`). The
// non-failure stops (interrupted, split, no-change-needed) render
// warn: never a failure's red.
function cardOutcomePill(c){const card=(c&&typeof c==='object')?c:null;
const o=card?(card.outcome||null):c;const cl=card?(card.classification||{}):{};
const cls=cl.category==='failure'?'bad':(cl.category==='success'?'ok':
(cl.category==='non_failure_stop'||cl.category==='in_progress')?'warn':
(o==='shipped'||o==='answered'||o==='no_change_needed')?'ok':((o==='failed')?'bad':'warn'));
return pill(cls,esc(String(o||'—').replace('_',' ')));}
function renderScorecards(d){const el=document.getElementById('scorecards');
const cards=d.scorecards||[];
if(!cards.length){el.innerHTML='<span class="dim">no finished runs in the trace store yet (run `spiral score`)</span>';return;}
rows='';cards.forEach(c=>{rows+='<tr><td><code>'+esc(c.item)+'</code></td><td>'+esc(c.run)+'</td>'+
'<td>'+cardOutcomePill(c)+'</td><td>'+esc(c.ci_red||0)+'</td><td>'+esc(c.fallbacks||0)+'</td>'+
'<td>'+fmtS(c.duration_s)+'</td><td>'+esc(c.ci_runs||0)+'</td><td>'+esc(c.runner||'—')+'</td><td>'+shortIso(c.finished_ts)+'</td></tr>';});
el.innerHTML='<table><tr><th>item</th><th>run</th><th>outcome</th><th>ci red</th><th>fallbacks</th><th>duration</th><th>ci runs</th><th>runner</th><th>finished</th></tr>'+rows+'</table>'+
'<div class="dim" style="padding:6px 8px 0">'+esc(cards.length)+' finished runs, newest first · in-flight runs score without a span until they finish</div>';}
async function pollScorecards(){try{const res=await fetch('/api/scorecards',{cache:'no-store'});
if(!res.ok)throw new Error('HTTP '+res.status);
renderScorecards(await res.json());}catch(e){document.getElementById('scorecards').innerHTML=
'<span class="dim">scorecards fetch failed: '+esc(String(e))+'</span>';}}
function pct(v){return v==null?'—':(100*v).toFixed(1)+'%';}
function metricsRow(f){const lead=(f.factory!=null)?('<code>'+esc(f.factory)+'</code>'):'<span class="dim">(fleet)</span>';
return '<tr><td>'+lead+'</td><td>'+esc(f.runs==null?'—':f.runs)+'</td><td>'+esc(f.items==null?'—':f.items)+
'</td><td>'+esc(f.items_shipped==null?'—':f.items_shipped)+'</td><td>'+pct(f.first_pass_ci_rate)+
'</td><td>'+pct(f.verifier_pass_rate)+'</td><td>'+pct(f.park_rate)+'</td><td>'+pct(f.fail_rate)+
'</td><td>'+pct(f.escaped_defect_rate)+'</td><td>'+(f.runs_per_shipped_item==null?'—':f.runs_per_shipped_item.toFixed(2))+
'</td><td>'+fmtS(f.median_duration_s)+'</td></tr>';}
function renderMetrics(d){const el=document.getElementById('metrics');
const m=d.metrics;if(!m){el.innerHTML='<span class="dim">no metrics'+
((d.error==null)?'':' — '+esc(d.error))+'</span>';return;}
let rows=metricsRow(m);
(d.by_factory||[]).forEach(f=>{rows+=metricsRow(f);});
el.innerHTML='<table><tr><th>version</th><th>runs</th><th>items</th><th>shipped</th>'+
'<th>first-pass CI</th><th>verifier pass</th><th>park</th><th>fail</th><th>escaped</th>'+
'<th>runs / shipped</th><th>median duration</th></tr>'+rows+'</table>'+
'<div class="dim" style="padding:6px 8px 0">over the finished runs of the trace store · '+
esc((d.by_factory||[]).length)+' factory version(s)</div>';}
async function pollMetrics(){try{const res=await fetch('/api/metrics',{cache:'no-store'});
if(!res.ok)throw new Error('HTTP '+res.status);
renderMetrics(await res.json());}catch(e){document.getElementById('metrics').innerHTML=
'<span class="dim">metrics fetch failed: '+esc(String(e))+'</span>';}}
// The pipelines section (issue #206): the stored definitions read from
// the list endpoint, each definition's live loop fold from its status
// read — the `now` pin keeps the elapsed times honest across the two
// hops. Every state is honest: an absent artifact, an empty list and
// loop-less traces say what they are, never a blank panel.
function renderPipelines(list,loopGroups){const el=document.getElementById('pipelines');
if(list.present===false){el.innerHTML='<span class="dim">no pipelines artifact yet — the first stored definition creates it</span>';return;}
const defs=list.pipelines||[];
if(!defs.length){el.innerHTML='<span class="dim">no pipeline definitions yet</span>';return;}
let rows=defs.map(function(p){const steps=p.steps||[];
const loops=steps.filter(function(s){return s.kind==='loop';}).length;
return '<tr><td><code>'+esc(p.name)+'</code></td><td>'+esc(steps.length)+' steps</td><td>'+esc(loops)+' loop'+(loops===1?'':'s')+'</td></tr>';}).join('');
el.innerHTML='<table><tr><th>definition</th><th>steps</th><th>loops</th></tr>'+rows+'</table>';
const live=(loopGroups||[]).flat();
if(!live.length){el.innerHTML+='<div class="dim" style="padding:6px 8px 0">no live loops in the trace store</div>';return;}
let liveRows=live.map(function(l){return '<tr><td><code>'+esc(l.pipeline)+'</code></td><td>'+esc(l.loop_name)+'</td><td>'+esc(l.item||'—')+'</td><td>'+(l.run==null?'—':'#'+esc(l.run))+'</td><td>'+esc(l.iteration)+'</td><td>'+pill(l.done?'ok':(l.status==='failed'?'bad':'warn'),l.status)+'</td><td>'+fmtS(l.elapsed_s)+'</td></tr>';}).join('');
el.innerHTML+='<div class="dim" style="padding:6px 8px 0">live loops ('+esc(live.length)+'), newest iteration deciding</div><table><tr><th>pipeline</th><th>loop</th><th>item</th><th>run</th><th>iter</th><th>status</th><th>elapsed</th></tr>'+liveRows+'</table>';}
async function pollPipelines(){try{const res=await fetch('/api/pipelines',{cache:'no-store'});
if(!res.ok)throw new Error('HTTP '+res.status);
const list=await res.json();
const defs=list.pipelines||[];
const now=Math.floor(Date.now()/1000);
const loopGroups=await Promise.all(defs.map(function(p){return fetch('/api/pipelines/'+encodeURIComponent(p.name)+'/status?now='+now,{cache:'no-store'}).then(function(r){return r.ok?r.json():{loops:[]};});}));
renderPipelines(list,loopGroups);}catch(e){document.getElementById('pipelines').innerHTML=
'<span class="dim">pipelines fetch failed: '+esc(String(e))+'</span>';}}
poll();
pollItems();setInterval(pollItems,5000);
initStageEvents();
initFailLogEvents();
initRetryEvents();
initArchiveEvents();
pollScorecards();setInterval(pollScorecards,5000);
pollMetrics();setInterval(pollMetrics,5000);
pollPipelines();setInterval(pollPipelines,5000);
// The credential-management console (issue #294): the list, the create
// form, and the per-row rotate and delete. The route is the document
// hash (#/runs default, #/credentials for this page) — both nav links
// stay live whatever the current hash, so a redirect can never strand
// the page: every path back is one click or one hash edit.
function credRow(c){const cls=c.status==='active'?'ok':(c.status==='revoked'?'bad':'warn');
return '<tr><td><code>'+esc(c.id)+'</code></td><td>'+esc(c.provider||'—')+'</td>'+
'<td class="dim">'+esc(c.member||'—')+'</td><td>'+pill(cls,esc(c.status||'?'))+
'</td><td>'+esc(c.version==null?'—':c.version)+'</td><td>'+shortIso(c.updated||c.created)+'</td>'+
'<td><button class="rbtn" data-rotate="'+esc(c.id)+'" type="button" title="seal a new version">rotate</button>'+
' <button class="rbtn" data-delete="'+esc(c.id)+'" type="button" title="remove the at-rest record">delete</button></td></tr>';}
async function pollCreds(){try{const res=await fetch('/api/credentials',{cache:'no-store'});
if(!res.ok)throw new Error('HTTP '+res.status);const d=await res.json();const el=document.getElementById('credRows');
document.getElementById('credRows').innerHTML=(d.credentials||[]).length?'<table><tr><th>id</th><th>provider</th><th>member</th><th>status</th><th>version</th><th>updated</th><th>ops</th></tr>'+
(d.credentials||[]).map(credRow).join('')+'</table>':'<span class="dim">no provider credentials yet — add one below or via `spiral credproxy add-token`</span>';}catch(e){
document.getElementById('credRows').innerHTML='<span class="dim">credentials fetch failed: '+esc(String(e))+'</span>';}}
function credMsg(text){document.getElementById('credMsg').textContent=text;}
async function createCred(){const member=document.getElementById('credMember').value.trim();
const provider=document.getElementById('credProvider').value.trim();
const secret=document.getElementById('credSecret').value;
if(!member||!provider||!secret){credMsg('member, provider and key are all required.');return;}
document.getElementById('credSecret').value='';credMsg('sealing…');
try{const res=await fetch('/api/credentials',{method:'POST',headers:{'Content-Type':'application/json'},
body:JSON.stringify({member:member,provider:provider,secret:secret})});
const data=await res.json().catch(function(){return null;});
if(!res.ok){credMsg('refused ('+res.status+'): '+((data&&(data.message||data.error))||'HTTP '+res.status));}
else{credMsg('credential '+((data||{}).credential||{}).id+' created — the key is sealed, never shown again.');
document.getElementById('credMember').value='';document.getElementById('credProvider').value='';}
}catch(e){credMsg('create failed: '+e);}
pollCreds();}
async function rotateCred(id){const secret=prompt('the new API key for '+id+' (the old version keeps serving pinned leases):');
if(!secret)return;
try{const res=await fetch('/api/credentials/'+encodeURIComponent(id)+'/rotate',
{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({secret:secret})});
const data=await res.json().catch(function(){return null;});
if(!res.ok){alert('rotate refused ('+res.status+'): '+((data&&(data.message||data.error))||'HTTP '+res.status));}
}catch(e){alert('rotate failed: '+e);}
pollCreds();}
async function deleteCred(id){if(!confirm('delete credential '+id+'? The at-rest record is removed — pinned runs lose their proxy.'))return;
try{const res=await fetch('/api/credentials/'+encodeURIComponent(id)+'/delete',
{method:'POST',headers:{'Content-Type':'application/json'},body:'{}'});
const data=await res.json().catch(function(){return null;});
if(!res.ok){alert('delete refused ('+res.status+'): '+((data&&(data.message||data.error))||'HTTP '+res.status));}
}catch(e){alert('delete failed: '+e);}
pollCreds();}
function initCredEvents(){document.getElementById('credAddBtn').addEventListener('click',function(){createCred();});
document.getElementById('credRows').addEventListener('click',function(e){const t=e.target;
if(!t||!t.getAttribute)return;const rot=t.getAttribute('data-rotate');const del=t.getAttribute('data-delete');
if(rot)rotateCred(rot);if(del)deleteCred(del);});}
function applyRoute(){const hash=location.hash||'#/runs';
const cred=hash==='#/credentials';
document.getElementById('pageRuns').style.display=cred?'none':'';
document.getElementById('pageCredentials').style.display=cred?'':'none';
document.getElementById('navRuns').style.opacity=cred?'.55':'1';
document.getElementById('navCredentials').style.opacity=cred?'1':'.55';
if(cred)pollCreds();}
window.addEventListener('hashchange',applyRoute);
applyRoute();
initCredEvents();
</script></body></html>
"""#;
