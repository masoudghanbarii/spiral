//! spiral_cli::page - the single-file dashboard (inline HTML/JS,
//! no CDN, auto-refreshed: the active-run poll runs fast while the fleet
//! works and backs off exponentially while idle, issue #260).
//!
//! The live active-agent count (issue #1709): the header's count pill
//! renders from the one `/api/running_agents` snapshot, so the pill and
//! the in-flight table share a revision and can never disagree (pitfall 1);
//! the pill is always mounted (pitfall 3) - `…` until the first fold
//! lands, never removed.

pub const PAGE: &str = r#"
<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<title>issue-agent · lifecycle</title>
<link rel="icon" type="image/png" href="/favicon.png">
<link rel="apple-touch-icon" href="/favicon.png">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="spiral-client" content="__SPIRAL_CLIENT__">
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
.scope-lock{border:1px solid var(--bad);background:rgba(248,81,73,.08)}
.scope-badge{display:inline-block;padding:3px 10px;border-radius:6px;font-size:12px;font-weight:700;
background:rgba(248,81,73,.2);color:var(--bad);border:1px solid var(--bad)}
a{color:var(--acc);text-decoration:none}
button.rbtn{cursor:pointer;background:var(--panel);color:var(--acc);border:1px solid var(--line);
border-radius:4px;font-size:11px;padding:1px 8px}
button.rbtn:disabled{cursor:not-allowed;color:var(--dim);opacity:.55}
timeline{font-size:11px}
</style></head><body>
<h1>issue-agent - lifecycle <span id="agents" class="pill dim">…</span></h1>
<div class="sub">local · loopback 127.0.0.1 only · 5s while runs are active, backoff while idle · <span id="refreshed" aria-live="polite">-</span></div>
<div id="buildbar" class="warnbar" role="status" style="display:none"><span id="buildMsg"></span>
<button id="buildReload" type="button" class="rbtn">reload</button>
<button id="buildDismiss" type="button" class="rbtn">dismiss</button></div>
<div id="warnbar"></div>
<h2>In-flight runs</h2><div class="panel" id="inflight"></div>
<h2>Queue</h2><div class="panel" id="queue"></div>
<h2>Inbox <span id="inboxBadge" class="pill dim">0</span></h2><div class="panel" id="inbox"></div>
<h2>Agent questions</h2><div class="panel" id="questions"></div>
<h2>Activity search</h2><div class="panel"><input id="activityQuery" type="search" aria-label="search activity" placeholder="search the activity lists" style="width:100%">
<div id="activityHits" style="max-height:300px;overflow:auto"></div></div>
<h2>Work items</h2>
<div class="dim"><label><input id="needsYouShow" type="checkbox"> show needs-you flags</label>
<label><input id="needsYouNotify" type="checkbox"> notify me when a flag is raised</label> <span id="needsYouNotifyState" role="status"></span></div>
<div class="panel" id="workitems"></div>
<div id="retryAlert" role="alert" aria-live="assertive"></div>
<div id="archiveAlert" role="alert" aria-live="assertive"></div>
<h2>Pipeline board</h2><div class="panel" id="board"></div>
<h2>Archived work items</h2><div class="panel" id="archived"></div>
<h2>Pipelines</h2><div class="panel" id="pipelines"></div>
<h2>Automations</h2><div class="panel" id="automations"></div>
<h2>Model providers</h2><div class="panel" id="providers"></div>
<div id="timelineBox" class="panel" style="display:none;margin-top:6px" role="dialog" aria-modal="true"
aria-labelledby="timelineTitle" aria-describedby="timelineMeta" tabindex="-1">
<div><b id="timelineTitle"></b> <span class="dim" id="timelineMeta"></span>
<button id="timelineStop" type="button" class="rbtn" data-ctl="stop" disabled>stop</button>
<button id="timelineResume" type="button" class="rbtn" data-ctl="resume" disabled>resume run</button>
<button id="timelineContinue" type="button" class="rbtn" data-ctl="continue" disabled>continue</button>
<button id="timelineClose" type="button" class="lens">✕ close</button></div>
<div id="timelineAlert" role="alert" aria-live="assertive" style="margin-top:4px"></div>
<div id="timelineCalls" style="margin-top:4px;max-height:200px;overflow:auto" aria-label="running tool calls"></div>
<div id="timelineRows" style="margin-top:4px;max-height:300px;overflow:auto"></div>
<textarea id="timelineFollowUp" rows="3" style="width:100%;margin-top:4px" aria-label="follow-up" placeholder="follow-up: send it to the task chat, or resume / continue the run with it"></textarea>
<button id="timelineSend" type="button" class="lens">send</button></div>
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
<h2>Factory secret scopes</h2><div class="dim" style="font-size:12px;margin-bottom:4px">Per-profile secret scope from factory.toml. Profiles marked <span class="scope-badge">SCOPED DOWN</span> are restricted to exactly the listed secrets; omitted lists follow the default policy (none). Excluded secrets are never injected.</div><div class="panel" id="factorySecretScopes" data-testid="factory-secret-scopes"></div>
<h2>Usage by agent</h2><div class="panel"><label>from <input id="usageFrom" type="date"></label> <label>to <input id="usageTo" type="date"></label> <span class="dim">UTC days, both included</span><div id="usage"></div></div>
<h2>Skill usage</h2><div class="panel"><input id="skillProject" placeholder="owner/repo" aria-label="skill project"> <input id="skillProvider" placeholder="provider" aria-label="skill provider"> <input id="skillModel" placeholder="model" aria-label="skill model"> <label>from <input id="skillFrom" type="date"></label> <label>to <input id="skillTo" type="date"></label><div id="skills"></div></div>
<h2>Run cap forecast</h2><div class="panel" id="forecast"></div>
<h2>Stream alerts</h2><div class="panel" id="alerts"></div>
<h2>Owner notifications</h2><div class="panel" id="outbox"></div>
<h2>Recent runs (25)</h2><div class="panel" id="runs"></div>
<h2>Stream health</h2><div class="panel" id="stream"></div>
<h2>Daemon</h2><div class="dim" id="state-root"></div><div class="panel" id="daemon"></div>
<h2>Trace maintenance</h2><div class="panel" id="maintenance"></div>
<div class="sub" id="sources" style="margin-top:16px"></div>
<script>
const esc=s=>(s==null)?'':String(s).replace(/[&<>"']/g,c=>({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));
const fmtS=s=>s==null?'-':(s<90?s+'s':(s<5400?(s/60).toFixed(1)+'m':(s/3600).toFixed(1)+'h'));
// Every token and item total reads through this: `spiral_core::run_log::compact_count`.
const compactCount=v=>{if(v==null)return '-';if(v<1000)return String(v);let i=0,step=100,t=Math.floor((v+50)/100);while(t>=10000&&i<2){i++;step*=1000;t=Math.floor((v+step/2)/step);}return Math.floor(t/10)+'.'+(t%10)+'kMB'[i];};
// Times (issue #5143): a relative age, bucketed as `spiral_core::app::relative_time`
// buckets it, with the exact date, time and zone on hover. `tickTimes` moves the
// labels on between polls. A stamp that does not parse is painted as it came.
const timeMs=s=>Date.parse(/(Z|[+-]\d\d:?\d\d)$/.test(s)?s:s+'Z');
function agoText(ms,now){const d=Math.floor((now-ms)/1000),a=Math.abs(d);if(a<8)return 'now';
const n=a<60?a+'s':a<3600?Math.floor(a/60)+'m':a<86400?Math.floor(a/3600)+'h':Math.floor(a/86400)+'d';return d<0?'in '+n:n+' ago';}
function relTime(s){if(!s)return '-';const ms=timeMs(String(s));if(isNaN(ms))return esc(s);
return '<time datetime="'+new Date(ms).toISOString()+'" title="'+esc(new Date(ms).toLocaleString(undefined,{dateStyle:'medium',timeStyle:'long'}))+'">'+agoText(ms,Date.now())+'</time>';}
function tickTimes(){const now=Date.now();
document.querySelectorAll('time[datetime]').forEach(el=>{el.textContent=agoText(Date.parse(el.getAttribute('datetime')),now);});}
function pill(cls,txt){return '<span class="pill '+cls+'">'+esc(txt)+'</span>';}
// The run pill of the in-flight/queue tables (issue #217): ok=success,
// bad=failed, warn=the non-failure stops (`interrupted`, `split`,
// `no_change_needed`) - visibly distinct from a failure, like the
// stage drawer's runStatusPill.
function runPill(r){if(r.status)return pill(r.status==='success'?'ok':(r.status==='failed'?'bad':'warn'),r.status);
if(r.in_flight)return pill('ok','in-flight');
if(r.flagged)return pill('warn',r.flagged);
return pill('warn','unknown');}
// The run-type badge (issue #289): keyed off the dedicated `run_type`
// field ONLY - never the command id, and never the automation/event/action
// display label, so two runs that share a command id still render their
// own origin. An unrecognised value renders no badge, never a wrong one.
const RUN_TYPE_LABELS={schedule:'Scheduled',manual:'Manual',retry:'Retry',fallback:'Fallback'};
function runTypeLabel(r){return RUN_TYPE_LABELS[String(r.run_type||'').toLowerCase()]||'';}
// The credential source (issue #357): the source kind that funded the
// run, always rendered when the run record carries one - the run's own
// field is the only authority, null renders nothing.
const CREDENTIAL_SOURCE_LABELS={run_override:'Run override',saved_secret:'Saved secret',connected_account:'Connected account',environment_default:'Environment default'};
function credentialSourceLabel(r){return CREDENTIAL_SOURCE_LABELS[String(r.credential_source||'').toLowerCase()]||'';}
function timeline(r){const parts=[];
const rt=runTypeLabel(r);if(rt)parts.push(pill('',rt));
const cs=credentialSourceLabel(r);if(cs)parts.push(pill('',cs));
if(r.seen_iso)parts.push('seen '+relTime(r.seen_iso));
if(r.queued_iso)parts.push('queued'+(r.queue_position!=null?' #'+esc(r.queue_position):'')+' '+relTime(r.queued_iso));
if(r.started_iso)parts.push('<b>started</b> '+relTime(r.started_iso));
(r.model_retries||[]).forEach(m=>parts.push('retry '+esc(m.model||'?')+' exit '+esc(m.exit_code)));
// The quota wait's own pill (issue #158): the pause the walk ended on,
// named by its token and its window - visibly apart from a model retry.
(r.quota_retries||[]).forEach(w=>parts.push('quota '+esc(w.token||'?')+' waited '+esc(w.wait_seconds!=null?w.wait_seconds+'s':'?')));
(r.exits||[]).forEach(x=>parts.push('agent_exit '+relTime(x.ts)+' code '+esc(x.exit_code)
 +(x.effort?' effort '+esc(x.effort):'')
 +(x.requested_effort&&x.requested_effort!==x.effort?' (asked '+esc(x.requested_effort)+')':'')+(x.advisor?' advisor '+esc(x.advisor):'')));
if(r.finished_iso)parts.push('<b>finished</b> '+relTime(r.finished_iso)+' '+fmtS(r.duration_s)
 +(r.effort||r.advisor?' <span class="dim">'+(r.effort?'effort '+esc(r.effort):'')
 +(r.effort&&r.advisor?' ':'')+(r.advisor?'advisor '+esc(r.advisor):'')+'</span>':''));
const models=(r.models||[]).join(' → ');
if(models)parts.push('<span class="dim">chain '+esc(models)+'</span>');
// The fetch tool's requested URLs (issue #1965): distinct from response
// URLs - these are the URLs the agent asked to fetch, shown as pills.
const fetchUrls=(r.requested_urls||[]);
if(fetchUrls.length)parts.push('<span class="dim">fetch '+fetchUrls.length+' URL'+(fetchUrls.length>1?'s':'')+'</span>');
if(!parts.length)parts.push('<span class="dim">(no timeline)</span>');
return parts.join(' → ');}
// The display label (issue #117): a custom automation's own name when
// the run's metadata carries one, else the event/action it came in by.
// The column key (`stage`) stays separate - it names the board column
// this row is placed in and is never the label, never a substring match.
function runLabel(r){if(r.automation!=null&&String(r.automation).trim()!=='')return String(r.automation);
if(r.event||r.action)return (r.event||'-')+'/'+(r.action||'-');return '-';}
function transcriptCell(r,live){const name=(r.log||'').split('/').pop()||'';
if(live)return '<code>'+esc(name)+'</code>';
if(r.snapshot==='pending')return '<span class="dim" title="archived snapshot landing">archiving…</span>';
if(r.snapshot==='unavailable')return '<span class="dim">-</span>';
return '<code>'+esc(name)+'</code>';}
function runDetail(r){const name=(r.log||'').split('/').pop()||'';
if(r.snapshot==='pending')return '⏳ summary pending - the withheld transcript shows once the archived snapshot is consumed.';
if(r.snapshot==='unavailable')return 'No archived summary for this run - its snapshot never landed.';
if(r.snapshot==='complete')return '<code>'+esc(name)+'</code>'+
(r.stage!=null?' <span class="dim">column '+esc(r.stage)+'</span>':'');
return '';}
function runRow(r,live){const el=r.total_run_s!=null?r.total_run_s:(r.duration_s!=null?r.duration_s:r.exit_duration_s);
const phases=(r.queue_s!=null&&r.execution_s!=null)?'queue '+fmtS(r.queue_s)+' · execution '+fmtS(r.execution_s)+(r.wait_s?' · wait '+fmtS(r.wait_s):''):'';
return '<tr tabindex="0" data-row="1" aria-label="run of #'+esc(r.issue)+'"><td>'+runPill(r)+'</td><td>#'+esc(r.issue)+'</td><td class="dim">'+
esc(String(r.repo||'').split('/')[1]||r.repo||'-')+'</td>'+
'<td>'+esc(runLabel(r))+'</td><td>'+esc(r.run_id==null?'-':r.run_id)+'</td>'+
'<td class="dim">'+esc(r.agent||'-')+(r.turn!=null?' <span class="pill">turn '+esc(r.turn)+'</span>':'')+'</td>'+
'<td>'+relTime(r.started_iso)+'</td><td title="'+esc((phases?'total run time - '+phases:'').trim())+'">'+(live?'<span class="dim">total '+fmtS(el)+'</span>':fmtS(el))+'</td>'+
'<td>'+transcriptCell(r,live)+'</td></tr>';}
const TH='<tr><th>status</th><th>issue</th><th>repo</th><th>event</th><th>run</th><th>agent</th><th>started</th><th>total run time</th><th>transcript</th></tr>';
async function poll(){try{const res=await fetch('/api/lifecycle',{cache:'no-store'});
// The not-found verdict (issue #289): a 404 is an answer, not a
// fault - the terminal state comes back immediately, the backoff
// schedule is never entered, and no further poll is scheduled.
if(res.status===404){terminalNotFound('HTTP 404 - the lifecycle source is gone');return;}
if(!res.ok)throw httpError(res.status);
const d=await res.json();render(d);
if(pollFailed){pollFailed=false;checkBuild();}
// The active-run poll's cadence (issue #260): runs in flight or queued
// read fast at POLL_FAST_MS; an idle board doubles its interval up to
// POLL_MAX_MS, so a dashboard left open alone does not cost the trace
// store a fixed 5-second read every five seconds of the day. A failed
// read returns to the fast cadence so a transient fault cannot hide a
// run that just started.
pollDelayMs=((d.in_flight&&d.in_flight.length)||(d.queue&&d.queue.length))?POLL_FAST_MS:Math.min(pollDelayMs*2,POLL_MAX_MS);
document.getElementById('refreshed').insertAdjacentText('beforeend',' · poll '+fmtS(pollDelayMs/1000));
// The running-agents poll rides the lifecycle poll's cadence (issue
// #1709): one fetch of /api/running_agents per poll tick drives the
// header count pill, so the pill and the in-flight table always read
// the same snapshot revision (pitfall 1).
pollRunning();}
catch(e){pollFailed=true;document.getElementById('refreshed').textContent='fetch failed: '+e;lifecycleFailed(e);
pollDelayMs=POLL_FAST_MS;}
finally{schedulePoll();}}
// The not-found indication (issue #289): the terminal 404 renders
// once - an honest, alert-role statement that the run detail source is
// gone - and the poll loop ends; a retried 404 is a parked view that
// says nothing new on any retry. The controller itself stops
// rescheduling once the verdict is terminal.
function terminalNotFound(reason){pollTerminal=true;
document.getElementById('warnbar').innerHTML=
'<div id="notFound" class="warnbar" role="alert">⚠ run detail source unavailable ('+esc(String(reason))+') - not found; not retrying</div>';
lifecycleFailed(httpError(404));}
// The backoff controller: one timer, armed each read with the last read's
// verdict - and at least POLL_FAST_MS - re-arms itself until the page is
// closed or the poll met a terminal answer. `poll()` reads once;
// `schedulePoll()` reads forever.
const POLL_FAST_MS=5000;
const POLL_MAX_MS=48000;
let pollDelayMs=POLL_FAST_MS;
let pollTimer=null;
let pollTerminal=false;
let pollFailed=false;
// The stale page (issue #5041): the server stamps the client it served into the
// page; `/api/client` names the one it serves now. Only a reply that carries a
// stamp counts, only the newest check may speak, and only a click reloads.
const isBuild=v=>/^(client\/|legacy-)/.test(v||'');
let loadedBuild='',newBuild='',dismissedBuild='',buildError='',buildDeclined=false,buildEpoch=0;
function unsentDraft(){return !!timelineItem&&document.getElementById('timelineFollowUp').value.trim()!=='';}
function showBuild(){const stale=newBuild!==''&&newBuild!==dismissedBuild;
const msg=!stale?(buildError?'could not check for a new dashboard build ('+buildError+')':'')
:(buildDeclined&&unsentDraft()?'reload declined: the follow-up box holds an unsent draft - send or clear it, then reload'
:'the server has a new dashboard build - this page is out of date');
document.getElementById('buildMsg').textContent=msg;
document.getElementById('buildbar').style.display=msg?'':'none';
document.getElementById('buildReload').style.display=stale?'':'none';
document.getElementById('buildDismiss').style.display=stale?'':'none';}
async function checkBuild(){if(!isBuild(loadedBuild))return;const mine=++buildEpoch;let found=null;
try{const res=await fetch('/api/client',{cache:'no-store'});
if(!res.ok)throw new Error('HTTP '+res.status);
// A sign-in or proxy page is not JSON: no stamp, so no verdict.
found=await res.json().catch(()=>null);}
catch(e){if(mine===buildEpoch){buildError=String(e);showBuild();}return;}
if(mine!==buildEpoch)return;
buildError='';const v=found&&found.version;
if(isBuild(v))newBuild=v===loadedBuild?'':v;
showBuild();}
function initBuildCheck(){
loadedBuild=document.querySelector('meta[name="spiral-client"]').getAttribute('content');
document.getElementById('buildReload').addEventListener('click',function(){
if(unsentDraft()){buildDeclined=true;showBuild();return;}location.reload();});
document.getElementById('buildDismiss').addEventListener('click',function(){dismissedBuild=newBuild;showBuild();});
window.addEventListener('online',checkBuild);
checkBuild();every(checkBuild,10000);}
function schedulePoll(){if(!pollTerminal&&!pollTimer)pollTimer=pageHidden()?null:setTimeout(function(){pollTimer=null;poll();},pollDelayMs);}
// Visibility-aware polling (issue #5919): every periodic read is owned here. A
// hidden page asks for nothing; one that returns reads each at once and only
// then arms its timer again. A browser that says nothing of visibility polls as
// before.
function pageHidden(){return document.visibilityState==='hidden';}
const polled=[];
function arm(p){clearInterval(p.timer);p.timer=pageHidden()?null:setInterval(p.read,p.ms);}
function every(read,ms){const p={read,ms,timer:null};polled.push(p);arm(p);}
function visibilityChanged(){clearTimeout(pollTimer);pollTimer=null;
if(pageHidden()){clearTimeout(activityTimer);polled.forEach(arm);return;}
if(!pollTerminal)poll();
if(timelineItem){clearTimeout(activityTimer);loadActivity();}
polled.forEach(p=>{p.read();arm(p);});}
document.addEventListener('visibilitychange',visibilityChanged);
// The single source of truth (issue #1709): ONE fetch of /api/running_agents
// drives the header count pill, so the number in the pill always equals the
// snapshot's rows - one snapshot revision, zero disagreement windows
// (pitfall 1). The pill is never removed and never hides at zero
// (pitfall 3): '…' until the first fold, then '0 running'.
let lastRunningRevision=-1;
// Overlapping reads settle in any order (issue #5161): a list takes an answer,
// or a failure, only when no read started later has already answered it.
const shown={};let asked=0;
async function latest(list,read,show,failed){const mine=++asked;
try{const d=await read();if(mine<(shown[list]||0))return;shown[list]=mine;show(d);}
catch(e){if(mine>=(shown[list]||0))failed(e);}}
async function getJson(url){const res=await fetch(url,{cache:'no-store'});
if(!res.ok)throw httpError(res.status);
return res.json();}
function httpError(status){const err=new Error('HTTP '+status);err.auth=status===401||status===403;return err;}
// Issue #5015: an answer that names an `error` is a failed read, never an
// empty one.
async function readRows(url){const d=await getJson(url);if(d.error)throw new Error(d.error);return d;}
// A failed refresh keeps the last good table and says it is stale; the next
// good answer repaints over the note. A `filtered` panel drops its rows (they
// answer the previous selection), and a refused caller sees none of them.
function panelFailed(id,what,filtered){return function(e){const el=document.getElementById(id);
const kept=!filtered&&!e.auth&&!!el.querySelector('table');
const note='<div class="warnbar" role="alert" data-read-failed>'+what+' fetch failed: '+esc(String(e))+
(e.auth?' - sign in again':'')+(kept?' - showing the last good data, now stale':'')+'</div>';
if(!kept){el.innerHTML=note;return;}
const old=el.querySelector('[data-read-failed]');if(old)old.remove();
el.insertAdjacentHTML('afterbegin',note);};}
// A live count nobody could read is unknown, never the last one.
function runningFailed(e){const p=document.getElementById('agents');p.className='pill dim';p.textContent='? running';
document.title='issue-agent';panelFailed('inflight','running agents')(e);}
function lifecycleFailed(e){runningFailed(e);
for(const id of ['queue','runs','stream','daemon','maintenance','sources'])panelFailed(id,'lifecycle')(e);}
function pollRunning(){return latest('running',()=>readRows('/api/running_agents'),renderRunning,runningFailed);}
function renderRunning(d){const n=d.count==null?0:d.count;
const pillEl=document.getElementById('agents');
pillEl.className='pill '+(n>0?'ok':'dim');
pillEl.textContent=n+' running';
pillEl.setAttribute('title','live active-agent count · revision '+(d.revision==null?'-':d.revision));
if(d.revision!=null)lastRunningRevision=d.revision;
document.title='issue-agent · '+(n>0?n+' running':'idle');
const held=new Map((d.owners||[]).map(o=>[o.item,o]));
document.getElementById('inflight').innerHTML=(d.owners===null?'<div class="warnbar" role="alert">⚠ run ownership ledger unreadable - owners unknown</div>':'')+
(!(d.agents||[]).length?'<span class="dim">none</span>':'<table><tr><th>item</th><th>phase</th><th>owner run</th><th>epoch</th><th>holder</th><th>claimed</th></tr>'+
d.agents.map(a=>{const o=held.get(a.agent_id)||{};return '<tr><td>'+esc(a.agent_id)+'</td><td>'+esc(a.phase)+'</td><td>'+esc(o.run==null?'-':o.run)+'</td><td>'+
esc(o.epoch==null?'-':o.epoch)+'</td><td class="dim">'+esc(o.holder||'-')+'</td><td>'+relTime(o.claimed_iso)+'</td></tr>';}).join('')+'</table>');
}
function supervisorCell(v){
if(!v)return '<span class="dim">-</span>';
return pill(v.state==='live'?'ok':(v.state==='parked'?'bad':'warn'),v.state)+' '+relTime(v.since)+(v.error?' <span class="dim">'+esc(v.error)+'</span>':'');}
function reconnectCell(r){
if(!r)return '<span class="dim">-</span>';
if(r.phase==='backing_off')return pill('warn','backing off')+' next try in '+esc(r.remaining_s)+'s of '+esc(r.retry_in)+'s (loss '+esc(r.streak)+')';
return pill('warn','connecting')+' (loss '+esc(r.streak)+')';}
function render(d){
document.getElementById('refreshed').innerHTML='updated '+relTime(d.generated_ts)+
' · parse_errors='+esc(d.parse_errors);
const bars=[];
if(d.error)bars.push('<div class="warnbar" role="alert">⚠ lifecycle build failed: '+esc(d.error)+'</div>');
if(d.parse_errors>0)bars.push('<div class="warnbar" role="alert">⚠ '+esc(d.parse_errors)+
' malformed daemon-log lines were skipped (parse_errors>0)</div>');
(d.journal_errors||[]).forEach(f=>bars.push('<div class="warnbar" role="alert">⚠ unreadable journal <code>'+
esc(f.path)+'</code> ('+esc(f.reason)+'): its records are missing from the queue and runs below</div>'));
const s=d.stream||{};
if(s.health==='down')bars.push('<div class="warnbar" role="alert">⚠ smee stream down - gap '+(fmtS(s.gap_s))+
(s.last_error?' (last error '+relTime(s.last_error)+')':'')+'</div>');
document.getElementById('warnbar').innerHTML=bars.join('');
// The in-flight table moved to `renderRunning` (issue #1709): it renders
// from the `/api/running_agents` snapshot so it and the header's count
// pill share one revision (pitfall 1). The lifecycle `in_flight` rows
// still feed the Recent runs table via `runRow`.
const q=document.getElementById('queue');
if(!d.queue.length)q.innerHTML='<span class="dim">empty</span>';
else q.innerHTML='<table><tr><th>pos (qsize)</th><th>issue</th><th>event/action</th><th>repo</th><th>agent</th><th>queued at</th><th>wait</th></tr>'+
d.queue.map(qe=>'<tr><td>#'+esc(qe.position)+'</td><td>#'+esc(qe.issue)+'</td><td>'+
esc(qe.event||'')+'/'+esc(qe.action||'')+'</td><td class="dim">'+
esc(String(qe.repo||'').split('/')[1]||'')+'</td><td class="dim">'+esc(qe.agent||'-')+(qe.turn!=null?' <span class="pill">turn '+esc(qe.turn)+'</span>':'')+'</td><td>'+relTime(qe.ts)+
(qe.stale?' <span class="pill warn">stale (daemon restarted)</span>':'')+'</td><td>'+fmtS(qe.elapsed_s)+'</td></tr>').join('')+'</table>'+
((d.queue_drops||[]).length?'<div class="dim" style="padding:6px 8px 0">recent queue_full_drop events: '+
compactCount(d.queue_drops.length)+'</div>':'');
const rr=document.getElementById('runs');
if(!d.recent_runs.length)rr.innerHTML='<span class="dim">no runs recorded (empty or missing daemon log + ledger)</span>';
else{rows='';d.recent_runs.forEach(r=>{const det=runDetail(r);
rows+=runRow(r,false)+
'<tr><td colspan="8" class="dim" style="font-size:11px">'+
(det?'<details class="runacc"><summary style="cursor:pointer">'+timeline(r)+'</summary>'+det+'</details>':timeline(r))+
'</td></tr>';});
rr.innerHTML='<table>'+TH+rows+'</table>';}
const st=document.getElementById('stream');
st.innerHTML='<table><tr><th>health</th><th>last open</th><th>last error</th><th>gap</th><th>last ready</th><th>reconnects</th><th>intake relay</th><th>supervisor</th></tr>'+
'<tr><td>'+(s.health==='down'?pill('bad','down'):(s.health==='up'?pill('ok','up'):pill('warn',s.health||'no-data')))+'</td>'+
'<td>'+relTime(s.last_open)+'</td><td>'+(s.last_error?relTime(s.last_error)+' <span class="bad">'+esc(((s.last_error_detail||{}).message)||(s.last_error_detail||{}).error||'')+(s.last_error_detail&&s.last_error_detail.class?' '+pill('warn',s.last_error_detail.class):'')+'</span>':'<span class="dim">-</span>')+
'</td><td>'+fmtS(s.gap_s)+(s.missed_window?' <span class="dim">'+esc(s.missed_window)+'</span>':'')+
'</td><td>'+relTime(s.last_ready)+'</td><td>'+esc(s.reconnects==null?'-':s.reconnects)+
'</td><td>'+reconnectCell(s.reconnect)+'</td><td>'+supervisorCell(s.supervisor)+'</td></tr></table>';
const dd=d.daemon;const dm=document.getElementById('daemon');
if(!dd)dm.innerHTML='<span class="dim">no `started` line found (empty or missing daemon log)</span>';
else{const sh=dd.secrets_hardening;const shTxt=sh?((sh.state==='protected'?'✓ protected':(sh.state==='warning_no_acl'?'⚠ warning: no ACL support (writes refused)':(sh.state==='failed'?'✗ hardening failed':'not checked')))+(sh.detail?' — '+sh.detail:'')):'not recorded';
dm.innerHTML='<table><tr><th>PID</th><th>version</th><th>model chain</th><th>uptime</th><th>started</th><th>watched repos</th><th>secrets hardening</th></tr>'+
'<tr><td>'+esc(dd.pid)+'</td><td>'+esc(dd.version)+'</td><td><code>'+esc((dd.model_chain||[]).join(' → '))+'</code></td>'+
'<td>'+fmtS(dd.uptime_s)+'</td><td>'+relTime(dd.started_iso)+'</td><td>'+esc(dd.repos==null?'-':dd.repos)+'</td><td>'+esc(shTxt)+'</td></tr></table>';}
// The trace store's maintenance health (issue #4680): the last bounded
// pass and the scheduler's next cadence - what maintenance is doing to
// the store, plainly. No pass yet reads as the dim never-ran line.
const mt=(d.maintenance||{}).scheduler?d.maintenance:null;const mn=document.getElementById('maintenance');
if(!mt||!mt.scheduler)mn.innerHTML='<span class="dim">trace maintenance has not run yet</span>';
else{const lp=mt.scheduler.last_outcome;const capped=mt.scheduler.consecutive_capped||0;
const started=lp?relTime(new Date(lp.started_ms).toISOString()):'-';
const inS=Math.max(0,((mt.scheduler.next_due_ms||0)-Date.now())/1000);
const capPill=lp&&lp.cap_hit?' '+pill('warn','capped'):'';
const backoff=capped>0?' <span class="dim">(backoff ×'+esc(capped)+')</span>':'';
mn.innerHTML='<table><tr><th>last pass</th><th>took</th><th>compacted</th><th>spans dropped</th><th>bytes reclaimed</th><th>commits</th><th>next cadence</th></tr>'+
(lp?'<tr><td>'+started+capPill+'</td><td>'+fmtS(lp.duration_ms/1000)+'</td><td>'+esc(lp.items_compacted)+'</td><td>'+esc(lp.spans_dropped)+'</td><td>'+esc(lp.bytes_reclaimed)+'</td><td>'+esc(lp.commits)+'</td><td>'+fmtS(inS)+backoff+'</td></tr>':'<tr><td colspan="7" class="dim">no pass recorded yet</td></tr>')+
'</table>';}
const ls=(d.ledger_sources||[]).map(x=>'<code>'+esc(x.path)+'</code>'+(x.unreadable?' <span class="pill bad">unreadable</span>':x.used?' <span class="pill ok">used</span>':(x.exists?'':' <span class="dim">missing</span>'))).join(' · ');
const lgs=(d.log_sources||[]).map((x,i)=>'file '+i+': '+esc(x.lines_parsed)+' lines, '+esc(x.parse_errors)+' malformed').join(' · ');
document.getElementById('sources').innerHTML='ledger: '+(ls||'<span class="dim">none discovered</span>')+
' <span class="dim">| ledger runs recorded: '+esc((d.ledger_stats||{}).runs_recorded==null?'-':d.ledger_stats.runs_recorded)+'</span><br>'+
'daemon log: '+(lgs||'<span class="dim">none discovered</span>')+
' <span class="dim">| loopback-only local tool; no deployment target</span>';
document.title='issue-agent · '+(d.in_flight.length?d.in_flight.length+' in flight':'idle');}
// The work-item state pill: bad = the failure states, ok = the
// moving/success states, warn = everything waiting or needing the
// operator - the non-failure stops included (issue #217):
// `interrupted` needs the operator, `partial` waits for the rest of
// its work; neither ever reads as `failed`.
function blockedNote(it){return it.blocked_reason?' <span class="dim">'+esc(String(it.blocked_reason).replace('_',' '))+'</span>':'';}
function itemStatePill(s){if(!s)return pill('dim','-');
// An archived item (issue #189) is deliberately shelved, not warning:
// the muted pill, the same hush the archived board paints.
if(s==='archived')return pill('dim','archived');
const cls=(s==='failed'||s==='rolled_back')?'bad':((s==='building'||s==='verifying'||s==='released'||s==='live'||s==='answered')?'ok':'warn');
return pill(cls,esc(String(s).replace('_',' ')));}
// The fast-path intent pill (issue #169): an item the intake resolved
// without a run - a health-check ping, an informational question -
// shows the intent that got it there, visibly a no-build answer next
// to its `answered` state. Every other item renders exactly as before.
function intentPill(it){if(!it||it.intent!=='health_check'&&it.intent!=='informational')return '';
return pill('ok','fast path · '+esc(String(it.intent).replace('_',' ')));}
// The sandbox allocation pill (issue #328): how the item's newest run
// got its sandbox - warm (the pool's inventory), cold (a fresh
// provision) or unknown (the pool didn't say) - read off the trace
// record, never inferred. An item with no recorded allocation renders
// nothing: the pre-#328 shape and the sandbox-less item look alike.
function allocationPill(it){const a=it&&it.sandbox_allocation;if(!a)return '';
const cls=a==='warm'?'ok':(a==='cold'?'warn':'dim');
return pill(cls,'sandbox '+esc(String(a).replace('_',' ')));}
// The usage-limit pause (issue #4686): why the item waits, until when and
// how many finished children it holds; on a held child's own row, that
// its result is held. Three distinct pauses, so a limit with no known
// reset never reads like one that ends by itself.
function holdPill(it){if(!it)return '';const p=it.quota_pause,out=[];
if(p){const when=p.state==='no_reset'?'no reset time, next try '+relTime(p.next_attempt_at)
:p.state==='awaiting_confirmation'?'needs confirmation '+relTime(p.deadline):'resets '+relTime(p.reset_at);
out.push('<span class="pill warn">paused on limit · '+when+(p.held?' · '+esc(p.held)+' held':'')+'</span>');}
if(it.result_delivery==='held')out.push(pill('dim','held for parent'));
return out.join(' ');}
// The task-to-run provenance (issue #113): the automation that executed
// the creating run and a copyable `run N` reference, one cell in the
// source panel. Nothing stamped renders the neutral placeholder - a
// task with no provenance looks exactly as it did before.
function sourceCell(it){const parts=[];
if(it.created_by_automation)parts.push(pill('warn',it.created_by_automation));
if(it.created_by_run!=null)parts.push('<code>run '+esc(it.created_by_run)+'</code>');
return parts.length?parts.join(' '):'<span class="dim">-</span>';}
// The retry action (issue #115): re-queue a failed run from the
// dashboard. One button per work item row, enabled only while the item's
// state is `failed` and the server reports a retry allowed; a submitted
// retry shows "restarting…" until the new attempt links (and the state
// fold moves the item out of failed), a refused one shows the server's
// message and restores the button. The permission gate is the serve
// surface itself: the endpoint is loopback-only (127.0.0.1), the same
// boundary every mutating `spiral` command uses, so the button only
// reaches a dashboard the operator is running on their own machine.
const retryBusy=new Set();
function retryCell(it){const r=it.retry||{};
 if(retryBusy.has(it.item))return pill('warn','retrying…');
 if(r.pending)return pill('warn','restarting…');
 if(it.state!=='failed'&&!(it.state==='blocked'&&!it.quota_pause)&&!(it.state==='parked'&&it.cli_update))return '<span class="dim">-</span>';
 return '<button type="button" class="rbtn" data-item="'+esc(it.item)+'"'+
 (r.allowed===false?' disabled':'')+
 ' title="'+esc(r.allowed===false?'retry unavailable: '+String(r.reason||'').replace(/_/g,' '):'retry the last failed run; re-reads the issue body and its acceptance criteria')+
 '">retry</button>';}
// The retry refusal message renders into the #retryAlert region
// (role="alert", aria-live="assertive") so a screen reader announces it;
// the native dialog stays for sighted operators (issue #236).
function retryAlert(msg){document.getElementById('retryAlert').innerHTML=
 '<div class="warnbar" role="alert">retry: '+esc(String(msg))+'</div>';}
// The run-lifecycle actions (issue #339): pause, resume and cancel of
// one work item's run, straight from the dashboard. The buttons render
// from the payload's `lifecycle` fold - `paused` when a pause is on
// record, and each command's refusal reason when the server would
// refuse it - never inferred; a refused command shows the server's
// message in the #retryAlert region and restores the button. The same
// loopback boundary every mutating button rides.
const lifecycleBusy=new Set();
function lifecycleCell(it){const l=it.lifecycle||{};
 if(lifecycleBusy.has(it.item))return pill('warn','steering…');
 if(l.paused)return '<button type="button" class="rbtn" data-resume="'+esc(it.item)+
  '" title="resume: the run continues from its last clean boundary">resume</button>';
 return '<button type="button" class="rbtn" data-pause="'+esc(it.item)+'"'+
  (l.pause_reason?' disabled':'')+
  ' title="'+esc(l.pause_reason?'pause unavailable: '+String(l.pause_reason).replace(/_/g,' '):'pause the run at its next turn boundary')+
  '">pause</button>';}
// Stop, resume and continue (issue #4678). The three are always drawn,
// disabled with the server's reason; their state is the payload's
// `control` fold. One request per item at a time: a button stays
// disabled from the click until the server's state says otherwise.
const controlBusy=new Set();
let lastItems=[];
const CONTROL_LABEL={stop:'stop',resume:'resume run',continue:'continue'};
function controlReason(it,verb){const c=it&&it.control;
 if(!c)return 'no_run';
 return c[verb+'_reason']||null;}
function controlState(it,verb){const busy=it&&controlBusy.has(it.item);
 const why=busy?'request_in_flight':controlReason(it,verb);
 return {disabled:!!why,title:why?verb+' unavailable: '+String(why).replace(/_/g,' '):CONTROL_LABEL[verb]+' the run'};}
function controlCell(it){let out='';
 ['stop','resume','continue'].forEach(function(verb){const s=controlState(it,verb);
  out+=' <button type="button" class="rbtn" data-ctl="'+verb+'" data-ctl-item="'+esc(it.item)+'"'+
  (s.disabled?' disabled':'')+' title="'+esc(s.title)+'">'+CONTROL_LABEL[verb]+'</button>';});
 if(it.control&&it.control.stop_pending)out+=' '+pill('warn','stop pending');
 if(it.control&&it.control.holding)out+=' '+pill('warn','holding queue');
 return out+' <button type="button" class="rbtn" data-timeline="'+esc(it.item)+'">timeline</button>';}
function newIdempotencyKey(){return window.crypto&&crypto.randomUUID?crypto.randomUUID()
 :String(Date.now())+'-'+String(Math.random()).slice(2);}
async function postControl(item,verb){if(controlBusy.has(item))return;
 if(!confirm(CONTROL_LABEL[verb]+' the run of '+item+'?'))return;
 const box=document.getElementById('timelineFollowUp');
 const inDrawer=timelineItem===item;
 const body={idempotency_key:newIdempotencyKey()};
 if(verb!=='stop'&&inDrawer&&box.value.trim())body.follow_up=box.value.trim();
 controlBusy.add(item);renderTimelineControls();pollItems();
 try{const res=await fetch('/api/runs/'+encodeURIComponent(item)+'/'+verb,
  {method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(body)});
  const data=await res.json().catch(function(){return null;});
  if(!res.ok){const msg=(data&&(data.message||data.error))||('HTTP '+res.status);
   controlAlert(item,verb+' refused ('+res.status+'): '+msg);}
  else{if(data&&data.control)lastItems.forEach(function(it){if(it.item===item)it.control=data.control;});
   if(body.follow_up)box.value='';}
 }catch(e){controlAlert(item,verb+' failed: '+e);}
 finally{await pollItems();controlBusy.delete(item);renderTimelineControls();pollItems();
  if(timelineItem===item)loadTimeline();}}
function controlAlert(item,msg){const html='<div class="warnbar" role="alert">run control: '+esc(String(msg))+'</div>';
 document.getElementById(timelineItem===item?'timelineAlert':'retryAlert').innerHTML=html;}
let timelineItem=null;
let timelineLastFocus=null;
function renderTimelineControls(){if(!timelineItem)return;
 const it=lastItems.find(function(x){return x.item===timelineItem;})||{item:timelineItem};
 [['timelineStop','stop'],['timelineResume','resume'],['timelineContinue','continue']].forEach(function(pair){
  const btn=document.getElementById(pair[0]);const s=controlState(it,pair[1]);
  btn.disabled=s.disabled;btn.title=s.title;});
 document.getElementById('timelineMeta').textContent='state '+(it.state||'-')
  +(needsYouShown&&it.needs_you?' · needs you: '+it.needs_you.reason+' ('+it.needs_you.source+')':'')
  +(it.control&&it.control.stop_pending?' · stop pending':'')
  +(it.control&&it.control.holding?' · holding the queue':'');}
function timelineRow(e){
 return '<div><span class="dim">'+relTime(e.ts)+'</span> '+esc(e.kind)+
  (e.run!=null?' <span class="dim">run '+esc(e.run)+'</span>':'')+
  (e.note?' <span class="dim">'+esc(e.note)+'</span>':'')+'</div>';}
// The activity list and its search read one route (issue #5183), so a
// match is always a row the item's list shows.
let activitySearch=0;
async function searchActivity(){const q=document.getElementById('activityQuery').value.trim();
 const box=document.getElementById('activityHits');const mine=++activitySearch;
 if(!q){box.textContent='';return;}
 try{const d=await getJson('/api/activity?q='+encodeURIComponent(q));if(mine!==activitySearch)return;
  box.innerHTML=d.entries.map(function(e){return '<div style="display:flex;gap:6px"><button type="button" class="rbtn" data-timeline="'+esc(e.item)+'">'+esc(e.item)+'</button>'+timelineRow(e)+'</div>';}).join('')
   ||'<span class="dim">no activity matches</span>';
  if(d.truncated)box.innerHTML+='<div class="dim">older matches are not shown</div>';}
 catch(e){if(mine===activitySearch)box.textContent='activity search failed: '+e.message;}}
// The needs-you flag (issue #5176): showing it and notifying about it are
// two switches, neither read by the other.
let needsYouShown=typeof localStorage==='undefined'||localStorage.getItem('needsYouShow')!=='false';
function needsYouPill(it){const f=it&&it.needs_you;
 return needsYouShown&&f?' '+pill('warn','needs you: '+f.reason+' ('+f.source+')'):'';}
async function initNeedsYou(){const show=document.getElementById('needsYouShow');
 const notify=document.getElementById('needsYouNotify');
 show.checked=needsYouShown;
 show.addEventListener('change',function(){needsYouShown=show.checked;
  localStorage.setItem('needsYouShow',String(needsYouShown));renderTimelineControls();pollItems();});
 notify.addEventListener('change',async function(){const state=document.getElementById('needsYouNotifyState');state.textContent='';
  try{const res=await fetch('/api/user_state',{method:'POST',headers:{'Content-Type':'application/json'},
    body:JSON.stringify({namespace:'app',key:'needs_you_notifications_enabled',value:notify.checked})});
   if(!res.ok)throw new Error('HTTP '+res.status);}
  catch(e){notify.checked=!notify.checked;state.textContent='not saved: '+e.message;}});
 try{const d=await getJson('/api/user_state?ns=app');
  notify.checked=(d.entries||[]).some(function(x){return x.key==='needs_you_notifications_enabled'&&x.value===true;});}
 catch(e){document.getElementById('needsYouNotifyState').textContent='setting unreadable';}}
async function loadTimeline(){const item=timelineItem;if(!item)return;
 const rows=document.getElementById('timelineRows');
 try{const d=await getJson('/api/activity?item='+encodeURIComponent(item));
  if(item!==timelineItem)return;
  rows.innerHTML=d.entries.map(timelineRow).join('');}
 catch(e){rows.textContent='timeline fetch failed: '+e;}}
let activityTimer=null;
let activityFetch=0;
function activityRow(c){const missing=c.context_missing?' · no '+c.context_missing.join(', '):'';
 return '<div><b>'+esc(c.tool)+'</b> <span class="dim">'+esc(c.status+' · '+c.title+' · '+c.message_id+missing)+
  '</span><pre style="margin:2px 0;white-space:pre-wrap">'+esc(c.arguments)+'</pre></div>';}
function callSummary(s){if(!s)return '';
 if(s.unavailable)return '<div class="dim">tool call counts unavailable: '+esc(s.unavailable)+'</div>';
 return '<div class="dim">tool calls: '+esc(s.succeeded+' succeeded · '+s.failed+' failed · '+s.interrupted+
  ' interrupted · '+s.running+' running (liveness unknown)'+(s.unknown?' · '+s.unknown+' unknown':'')+
  ' · '+s.total+' counted in '+s.messages_read+' messages of this run in its newest session'+
  (s.complete?'':', older ones not read')+'; child sessions not counted')+'</div>';}
async function loadActivity(){const item=timelineItem;if(!item)return;const mine=++activityFetch;
 const box=document.getElementById('timelineCalls');let ended=false;
 try{const res=await fetch('/api/runs/'+encodeURIComponent(item)+'/activity',{cache:'no-store'});
  if(mine!==activityFetch)return;
  if(res.status===404){box.textContent='';}
  else{const data=await res.json();if(mine!==activityFetch)return;
   if(!res.ok)throw new Error(data.message||('HTTP '+res.status));
   ended=data.ended;box.innerHTML=callSummary(data.summary)+data.calls.map(activityRow).join('');}}
 catch(e){if(mine!==activityFetch)return;box.textContent='activity fetch failed: '+e.message;}
 if(!ended&&!pageHidden())activityTimer=setTimeout(loadActivity,2000);}
function stopActivity(){activityFetch++;clearTimeout(activityTimer);
 document.getElementById('timelineCalls').textContent='';}
function openTimeline(item){stopStage();stopFailLog();
 timelineItem=item;timelineLastFocus=document.activeElement;
 document.getElementById('timelineTitle').textContent='timeline · '+item;
 document.getElementById('timelineAlert').innerHTML='';
 document.getElementById('timelineRows').innerHTML='<span class="dim">loading…</span>';
 document.getElementById('timelineFollowUp').value='';
 const box=document.getElementById('timelineBox');
 box.style.display='';renderTimelineControls();issueFocus(box);loadTimeline();stopActivity();loadActivity();}
function stopTimeline(){stopActivity();document.getElementById('timelineBox').style.display='none';timelineItem=null;
 if(timelineLastFocus){timelineLastFocus.focus();timelineLastFocus=null;}}
function timelineTrap(ev){const box=document.getElementById('timelineBox');
 if(box.style.display==='none')return;
 if(ev.key==='Escape'){stopTimeline();return;}
 if(ev.key!=='Tab')return;
 const els=focusablesIn(box);if(!els.length)return;
 const first=els[0],last=els[els.length-1];
 if(ev.shiftKey&&document.activeElement===first){ev.preventDefault();last.focus();}
 else if(!ev.shiftKey&&document.activeElement===last){ev.preventDefault();first.focus();}
 else if(!box.contains(document.activeElement)){ev.preventDefault();first.focus();}}
async function sendFollowUp(){const item=timelineItem;const box=document.getElementById('timelineFollowUp');
 const text=box.value.trim();if(!item||!text)return;
 try{const res=await fetch('/api/items/'+encodeURIComponent(item)+'/chat',
  {method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({text:text})});
  const data=await res.json().catch(function(){return null;});
  if(!res.ok)throw new Error((data&&(data.message||data.error))||('HTTP '+res.status));
  box.value='';document.getElementById('timelineAlert').textContent='sent to the task chat';loadTimeline();}
 catch(e){controlAlert(item,'send failed: '+e.message);}}
function initControlEvents(){document.addEventListener('click',function(e){
 const btn=e.target&&e.target.closest?e.target.closest('button[data-ctl],button[data-timeline]'):null;if(!btn)return;
 if(btn.hasAttribute('data-timeline'))openTimeline(btn.getAttribute('data-timeline'));
 else{const item=btn.getAttribute('data-ctl-item')||timelineItem;
  if(item)postControl(item,btn.getAttribute('data-ctl'));}});
 document.getElementById('timelineClose').addEventListener('click',stopTimeline);
 document.getElementById('timelineSend').addEventListener('click',sendFollowUp);
 document.getElementById('timelineBox').addEventListener('keydown',timelineTrap);}
function lifecycleAlert(msg){document.getElementById('retryAlert').innerHTML=
 '<div class="warnbar" role="alert">run lifecycle: '+esc(String(msg))+'</div>';}
async function postLifecycleAction(item,verb){if(lifecycleBusy.has(item))return;
 if(!confirm(verb+' the run of '+item+'?'))return;
 lifecycleBusy.add(item);pollItems();
 try{const res=await fetch('/api/runs/'+encodeURIComponent(item)+'/'+verb,
  {method:'POST',headers:{'Content-Type':'application/json'},body:'{}'});
  const data=await res.json().catch(function(){return null;});
  if(!res.ok){const msg=(data&&(data.message||data.error))||('HTTP '+res.status);
   lifecycleAlert(verb+' refused ('+res.status+'): '+msg);}
 }catch(e){lifecycleAlert(verb+' failed: '+e);}
 finally{lifecycleBusy.delete(item);pollItems();}}
function pauseItem(item){postLifecycleAction(item,'pause');}
function resumeItem(item){postLifecycleAction(item,'resume');}
function initLifecycleEvents(){const el=document.getElementById('workitems');
 el.addEventListener('click',function(e){const t=e.target;const btn=t&&t.closest?t.closest('button.rbtn'):null;
 if(!btn)return;
 if(btn.hasAttribute('data-pause'))pauseItem(btn.getAttribute('data-pause'));
 else if(btn.hasAttribute('data-resume'))resumeItem(btn.getAttribute('data-resume'));});}
async function retryItem(item){if(retryBusy.has(item))return;
 if(!confirm('retry the last failed run of '+item+'?'))return;
 retryBusy.add(item);pollItems();
 try{const res=await fetch('/api/runs/'+encodeURIComponent(item)+'/retry',
  {method:'POST',headers:{'Content-Type':'application/json'},body:'{}'});
  const data=await res.json().catch(function(){return null;});
  if(!res.ok){const msg=(data&&(data.message||data.error))||('HTTP '+res.status);
   retryAlert('refused ('+res.status+'): '+msg);}
 }catch(e){retryAlert('failed: '+e);}
 finally{retryBusy.delete(item);pollItems();}}
function initRetryEvents(){const el=document.getElementById('workitems');
 el.addEventListener('click',function(e){const t=e.target;const btn=t&&t.closest?t.closest('button.rbtn'):null;
 if(btn&&btn.hasAttribute('data-faillog'))return; // the failure-log viewer's own button (issue #193)
 if(btn&&(btn.hasAttribute('data-pause')||btn.hasAttribute('data-resume')))return; // the run-lifecycle buttons (issue #339)
 if(btn&&(btn.hasAttribute('data-ctl')||btn.hasAttribute('data-timeline')))return; // stop, resume, continue (issue #4678)
 if(btn&&!btn.hasAttribute('data-archive')&&!btn.hasAttribute('data-restore'))retryItem(btn.getAttribute('data-item'));});}
// The archive/restore actions (issue #189): shelve a work item out of
// the active boards - the archive carries the confirmation the API
// requires (the endpoint refuses anything else), the restore brings the
// item back to its pre-archive state. A refused action shows the
// server's message and restores the button; the dispatch listens on the
// document so the buttons work from the table and the archived board.
const archiveBusy=new Set();
function archiveAlert(msg){document.getElementById('archiveAlert').innerHTML=
 '<div class="warnbar" role="alert">archive: '+esc(String(msg))+'</div>';}
function restoreBtn(it){return '<button type="button" class="rbtn" data-restore="'+esc(it.item)+
 '" title="restore: back to the state it held at the archive moment">restore</button>';}
function archiveCell(it){return it.archived===true||it.state==='archived'
 ?restoreBtn(it)
 :'<button type="button" class="rbtn" data-archive="'+esc(it.item)+
  '" title="archive: out of the active boards, timeline stays readable, restorable">archive</button>';}
async function postArchiveAction(item,verb,body){if(archiveBusy.has(item))return;archiveBusy.add(item);pollItems();
 try{const res=await fetch('/api/items/'+encodeURIComponent(item)+'/'+verb,
  {method:'POST',headers:{'Content-Type':'application/json'},body:body});
  const data=await res.json().catch(function(){return null;});
  if(!res.ok){const msg=(data&&(data.message||data.error))||('HTTP '+res.status);
   archiveAlert(verb+' refused ('+res.status+'): '+msg);}
 }catch(e){archiveAlert(verb+' failed: '+e);}
 finally{archiveBusy.delete(item);pollItems();}}
function archiveItem(item){if(!confirm('archive '+item+'? it leaves the active boards and can be restored'))return;
 postArchiveAction(item,'archive','{"confirm":true}');}
function restoreItem(item){postArchiveAction(item,'restore','{}');}
function initArchiveEvents(){document.addEventListener('click',function(e){
 const btn=e.target&&e.target.closest?e.target.closest('button.rbtn'):null;if(!btn)return;
 if(btn.hasAttribute('data-archive'))archiveItem(btn.getAttribute('data-archive'));
 else if(btn.hasAttribute('data-restore'))restoreItem(btn.getAttribute('data-restore'));});}
// The archived board (issue #189): the put-away work items, one table -
// item, the muted pill, the archive moment's last activity and the
// restore button. An archived item is never deleted and never edited:
// the trace store stays append-only, the timeline stays readable, and
// the restore is one click (the document-level listener above serves
// these buttons the same as the work-items table's). Rendered from the
// same payload the board reads, so one poll keeps both honest.
function renderArchived(items){const el=document.getElementById('archived');
const archived=(items||[]).filter(function(it){return it.archived===true||it.state==='archived';});
if(!archived.length){el.innerHTML='<span class="dim">nothing archived - a work item put away with its restore button waits here</span>';return;}
rows='';archived.forEach(function(it){rows+='<tr tabindex="0" data-row="1"><td><code>'+esc(it.item)+
 '</code></td><td>'+itemStatePill(it.state)+'</td><td class="dim">'+relTime(it.last_ts)+
 '</td><td>'+restoreBtn(it)+'</td></tr>';});
el.innerHTML='<table><tr><th>item</th><th>state</th><th>last activity</th><th>restore</th></tr>'+rows+'</table>';}
function renderItems(d){const el=document.getElementById('workitems');
const items=d.items||[];
lastItems=items;renderTimelineControls();if(timelineItem)loadTimeline();
if(!items.length){el.innerHTML='<span class="dim">no work items in the trace store yet (run `spiral ingest`)</span>';return;}
rows='';items.forEach(it=>{const diag=it.failure_log?'<button type="button" class="rbtn" data-faillog="'+esc(it.item)+'" title="diagnose in page: the run log '+esc(it.failure_log)+'">failure log</button>':'';
rows+='<tr tabindex="0" data-row="1"><td><code>'+esc(it.item)+'</code></td><td>'+itemStatePill(it.state)+(it.cancel_reason?'<div class="dim">'+esc(it.cancel_reason)+'</div>':'')+blockedNote(it)+needsYouPill(it)+(it.wait?' <span class="dim">waiting since '+relTime(it.wait.since)+': '+esc(it.wait.reason)+'</span>':'')+(intentPill(it)?' '+intentPill(it):'')+(allocationPill(it)?' '+allocationPill(it):'')+(holdPill(it)?' '+holdPill(it):'')+(diag?' '+diag:'')+cliUpdateNote(it)+workTypePill(it)+backgroundNote(it)+
'</td><td>'+sourceCell(it)+'</td><td>'+esc(it.owner||'-')+'</td><td class="dim">'+esc(it.agent||'-')+'</td><td>'+esc((it.runs||[]).length)+'</td><td>'+esc(it.retries||0)+'</td><td title="'+esc((it.action_ambiguous?('ambiguous '+it.action_ambiguous+' · '):'')+'action failures '+(it.action_failures||0))+'">'+esc(it.action_failures||0)+'</td><td>'+relTime(it.last_ts)+'</td><td>'+retryCell(it)+'</td><td>'+lifecycleCell(it)+controlCell(it)+'</td><td>'+archiveCell(it)+'</td></tr>';});
el.innerHTML='<table><tr><th>item</th><th>state</th><th>source</th><th>owner</th><th>agent</th><th>runs</th><th>retries</th><th>action failures</th><th>last activity</th><th>retry</th><th>run control</th><th>archive</th></tr>'+rows+'</table>'+
'<div class="dim" style="padding:6px 8px 0">trace store parse_errors: '+esc(d.parse_errors==null?'-':d.parse_errors)+'</div>'+
((d.unreadable_items||[]).length?'<div class="warnbar" role="alert">⚠ history could not be read for '+esc(d.unreadable_items.join(', '))+': their state is unknown, not empty</div>':'');
renderBoard(d);}
const BOARD=['intake','plan','build','verify','merge','release','deploy','blocked','failed','improve'];
const STATE_TO_STAGE={seen:'intake',queued:'plan',building:'build',verifying:'verify',review_pending:'verify',merged:'merge',released:'release',live:'deploy',blocked:'blocked',failed:'failed',parked:'failed',rolled_back:'failed',cancelled:'failed',closed:'improve',answered:'improve',stopped:'build',resuming:'build',continued:'build'};
const STAGE_DEBOUNCE_MS=300;
function debounce(fn,ms){let timer=null;return function(){clearTimeout(timer);const self=this,args=arguments;timer=setTimeout(function(){fn.apply(self,args);},ms);};}
// The run-status pill (issue #217): ok = success, bad = failed, warn =
// everything else - deliberately the non-failure stops' class:
// `interrupted` (a timeout or signal kill), `split` and
// `no_change_needed` (the agent's own stop marks) render warn, visibly
// distinct from a failure's bad. `in flight` stays warn too.
function runStatusPill(s){const cls=s==='success'?'ok':(s==='failed'?'bad':'warn');return pill(cls,esc(s==null?'in flight':String(s).replace('_',' ')));}
function stageRunRow(r){return '<div class="card" tabindex="0" data-row="1">'+runStatusPill(r.status)+' <b>run '+esc(r.run)+'</b>'+
(r.item?' <code>'+esc(r.item)+'</code>':'')+' <span class="dim">'+relTime(r.first_ts)+' → '+
relTime(r.last_ts)+' · '+esc(r.touches)+' span(s) · kind '+esc(r.last_kind||'')+
' · chain '+(r.chain&&r.chain.length?esc(r.chain.join(', ')):'-')+
(r.chain_truncated?' <span class="warn">… truncated</span>':'')+'</span></div>';}
const stageState={stage:null,status:'',filter:'',cursor:null,items:[]};
function stageParams(reset){const p=['stage='+encodeURIComponent(stageState.stage)];
if(stageState.status)p.push('status='+encodeURIComponent(stageState.status));
if(stageState.filter)p.push('filter='+encodeURIComponent(stageState.filter));
if(stageState.cursor&&!reset)p.push('cursor='+encodeURIComponent(stageState.cursor));
return p.join('&');}
let stageFetch=0;
async function loadStage(reset){if(!stageState.stage)return;const mine=++stageFetch;
try{const d=await getJson('/api/stage_history?'+stageParams(reset));
if(mine!==stageFetch)return;
if(reset)stageState.items=[];
stageState.items=stageState.items.concat(d.runs||[]);
stageState.cursor=d.next_cursor||null;renderStage(d);
const err=document.getElementById('stageError');err.textContent='';
document.getElementById('stageFilter').removeAttribute('aria-invalid');}catch(e){
if(mine!==stageFetch)return;
const err=document.getElementById('stageError');
err.textContent='stage history fetch failed: '+esc(String(e));
document.getElementById('stageFilter').setAttribute('aria-invalid','true');}}
function renderStage(d){document.getElementById('stageMeta').textContent=
(d.total==null?'-':d.total)+' run(s)'+(d.parse_errors?', parse_errors='+d.parse_errors:'');
document.getElementById('stageRows').innerHTML=stageState.items.map(stageRunRow).join('')||
'<span class="dim">no runs recorded for this stage (empty trace store?)</span>';
document.getElementById('stageMore').style.display=d.next_cursor?'':'none';}
function openStageDrawer(stage,status){stageState.stage=stage;stageState.status=status||'';
stageState.filter='';stageState.cursor=null;stageState.items=[];
document.getElementById('stageFilter').value='';document.getElementById('stageStatus').value=stageState.status;
stopTimeline();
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
// open, Tab and Shift+Tab cycle within it and Escape dismisses it -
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
// (`/api/items/{item}/failure-log`) and rendered here - the route's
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
 document.getElementById('failLogMeta').textContent='state '+(d.state||'-')
  +(d.failure_reason?' · reason '+String(d.failure_reason).replace(/_/g,' '):'')
  +(d.failed_step?' · step '+String(d.failed_step).replace(/_/g,' '):'')
  +(d.failure_cause?' · cause: '+d.failure_cause:'')
  +(d.reason_class?' · class '+String(d.reason_class).replace(/_/g,' '):'')
  +(d.last_reply?' · last reply: '+d.last_reply:'')
  +(d.truncated?' · older content exists, page back for it':'');
 const warn=document.getElementById('failLogWarn');
 warn.innerHTML=(d.missing||[]).map(m=>'<div class="warnbar" role="alert">⚠ '
  +esc(m.name||'the run log')+' is missing: '+esc(m.reason||'not on the store')+'</div>').join('');
 const slices=(d.log_slices||[]);
 document.getElementById('failLogBody').innerHTML=
  slices.length?slices.map(failLogSliceRow).join(''):'<span class="dim">no slices served - see the alert above</span>';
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
 stopTimeline();stopStage(); // one drawer at a time - the stage drawer's trap and this one cannot fight (issue #236 pattern)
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
  // window's start offset; the route answers the window before it -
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
initNeedsYou();
document.getElementById('activityQuery').addEventListener('input',debounce(searchActivity,250));
document.getElementById('activityHits').addEventListener('click',function(e){const btn=e.target.closest('button[data-timeline]');
 if(btn)openTimeline(btn.getAttribute('data-timeline'));});
makeListNavigable('archived','tr[data-row]');
makeListNavigable('stageRows','[data-row]');}
function renderBoard(d){const items=(d.items||[]).filter(it=>!(it.archived===true||it.state==='archived'));
// The archived board (issue #189): an archived item never falls into a
// pipeline column (the unmapped-state fallback would drag it to intake)
// and never vanishes - its own panel below lists it, restore-ready.
renderArchived(d.items);const cols={};
BOARD.forEach(function(stage){cols[stage]=[];});
items.forEach(function(it){cols[STATE_TO_STAGE[String(it.state||'')]||'intake'].push(it);});
let out='<table style="table-layout:fixed"><tr>';
BOARD.forEach(function(stage){const clickable=stage!=='failed'&&stage!=='blocked';
const count='<span class="dim">'+compactCount(cols[stage].length)+'</span>';
out+=clickable?('<th><button type="button" class="lens lbtn" data-stage="'+stage+
 '" title="open stage history">'+stage+' '+count+'</button></th>')
:('<th>'+stage+' '+count+'</th>');});
out+='</tr></table><table style="table-layout:fixed"><tr>';
BOARD.forEach(function(stage){out+='<td style="vertical-align:top">';
cols[stage].forEach(function(it){var ip=intentPill(it);
out+='<div class="card"><code>'+esc(it.item)+'</code> '+itemStatePill(it.state)+(it.cancel_reason?' <span class="dim">'+esc(it.cancel_reason)+'</span>':'')+blockedNote(it)+(ip?' '+ip:'')+(holdPill(it)?' '+holdPill(it):'')+
'<div class="dim">runs '+esc(it.run_count==null?(it.runs||[]).length:it.run_count)+
(it.latest_run_status==null?'':' · latest '+runStatusPill(it.latest_run_status))+
(it.last_outcome==null?'':' · outcome '+cardOutcomePill(it.last_outcome))+'</div></div>';});
if(!cols[stage].length)out+='<span class="dim">-</span>';
out+='</td>';});
out+='</tr></table><div class="dim" style="padding:4px 8px 0">a stage column header opens that stage\'s run history (issue #103); task cards carry run context</div>';
document.getElementById('board').innerHTML=out;}
function renderInbox(d){const badge=document.getElementById('inboxBadge');
badge.textContent=d.unread;badge.className='pill '+(d.unread?'warn':'dim');
const unread=d.entries.filter(function(x){return !x.read;}).map(function(x){return x.id;});
let rows=d.entries.map(function(x){return '<tr'+(x.read?' class="dim"':'')+'><td><code>'+esc(x.item)+'</code></td><td>'+esc(x.kind.replace(/_/g,' '))+(x.detached?' '+pill('dim','detached'):'')+'</td><td>'+relTime(x.since)+'</td><td>'+(x.read?'read':'<button type="button" data-inbox-read="'+esc(x.id)+'">mark read</button>')+'</td></tr>';}).join('');
document.getElementById('inbox').innerHTML=rows?(unread.length?'<button type="button" data-inbox-read="'+esc(unread.slice(0,500).join(' '))+'">mark all read</button>':'')+'<table>'+rows+'</table>':'<span class="dim">nothing needs attention</span>';}
function pollInbox(){return latest('inbox',()=>getJson('/api/inbox'),renderInbox,panelFailed('inbox','inbox'));}
function renderQuestions(d){const rows=d.questions.map(function(x){const open=x.status==='open'&&x.answer==null;
return '<tr'+(open?'':' class="dim"')+'><td><code>'+esc(x.item)+'</code></td><td>'+esc(x.question)+'<div class="dim">at '+esc(x.position)+'</div>'+(x.answer==null?'':'<div>answer: '+esc(x.answer)+'</div>')+'</td><td>'+esc(x.status==='open'&&x.answer!=null?'answered, waiting to resume':x.status)+'</td><td>'+(open?'<button type="button" data-answer="'+esc(x.token)+'">answer</button>':'')+'</td></tr>';}).join('');
document.getElementById('questions').innerHTML=rows?'<table>'+rows+'</table>':'<span class="dim">no agent has asked anything</span>';}
function pollQuestions(){return latest('questions',()=>getJson('/api/questions'),renderQuestions,panelFailed('questions','agent questions'));}
async function answerQuestion(token){const answer=window.prompt('Answer for the agent');if(!answer)return;
 try{const res=await fetch('/api/questions/answer',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({token:token,answer:answer})});
 if(!res.ok)throw new Error('HTTP '+res.status);await pollQuestions();}
 catch(e){panelFailed('questions','answer')(e);}}
async function markInboxRead(ids){try{const res=await fetch('/api/inbox/read',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({ids:ids})});
 if(!res.ok)throw new Error('HTTP '+res.status);await pollInbox();}
 catch(e){panelFailed('inbox','mark read')(e);}}
function workTypePill(it){return it&&it.work_type?' '+pill('ok',esc(it.work_type)):'';}
function backgroundNote(it){const f=it&&it.background_failures;if(!f||!f.length)return '';
 return '<div class="warnbar">background step failed: '+f.map(function(x){return esc(x.step)+' (run '+esc(x.run)+', '+relTime(x.ts)+')';}).join(', ')+'</div>';}
function cliUpdateNote(it){const c=it&&it.cli_update;if(!c)return '';
 return '<div class="warnbar">agent CLI update: needs '+esc(c.required)+', resolved '+esc(c.resolved||'unknown')+' ('+(c.ownership==='app'?'app-managed':'your own install')+')<ol>'+c.steps.map(function(s){return '<li>'+esc(s)+'</li>';}).join('')+'</ol></div>';}
// The board and the archive are drawn from the same rows: a refused caller
// loses them too.
function itemsFailed(e){panelFailed('workitems','work items')(e);
if(e.auth){lastItems=[];for(const id of ['board','archived'])panelFailed(id,'work items')(e);}}
function pollItems(){return latest('workitems',()=>readRows('/api/workitems'),renderItems,itemsFailed);}
// The outcome pill (issue #217): the class comes from the card's own
// `classification` when the API spells one - `failure` bad, `success`
// ok, `non_failure_stop` and `in_progress` warn - falling back to the
// outcome word for payloads older than the classifier. Also takes a
// bare outcome word (the work-item card's `last_outcome`). The
// non-failure stops (interrupted, split, no-change-needed) render
// warn: never a failure's red.
function cardOutcomePill(c){const card=(c&&typeof c==='object')?c:null;
const o=card?(card.outcome||null):c;const cl=card?(card.classification||{}):{};
const cls=cl.category==='failure'?'bad':(cl.category==='success'?'ok':
(cl.category==='non_failure_stop'||cl.category==='in_progress')?'warn':
(o==='shipped'||o==='answered'||o==='no_change_needed')?'ok':((o==='failed')?'bad':'warn'));
return pill(cls,esc(String(o||'-').replace('_',' ')));}
// Issue #5292: input counts the cached prompt, output the thinking tokens.
function tokCells(t){if(!t)return '<td>-</td><td>-</td>';
return '<td>'+compactCount(t.input+t.cached_input)+' / '+compactCount(t.output+t.reasoning)+'</td><td>'+
(t.tokens_per_second==null?'-':Math.round(t.tokens_per_second))+'</td>';}
function renderScorecards(d){const el=document.getElementById('scorecards');
const cards=d.scorecards||[];
const lost=(d.unreadable_items||[]).length?'<div class="warnbar" role="alert">⚠ history could not be read for '+esc(d.unreadable_items.join(', '))+': their runs are missing here</div>':'';
if(!cards.length){el.innerHTML=lost||'<span class="dim">no finished runs in the trace store yet (run `spiral score`)</span>';return;}
rows='';cards.forEach(c=>{rows+='<tr><td><code>'+esc(c.item)+'</code></td><td>'+esc(c.run)+'</td>'+
'<td>'+cardOutcomePill(c)+(c.reason_class?' <span class="dim" title="'+esc(c.last_reply||'')+'">'+esc(String(c.reason_class).replace(/_/g,' '))+'</span>':'')+'</td><td>'+esc(c.ci_red||0)+'</td><td>'+esc(c.fallbacks||0)+'</td>'+
'<td>'+fmtS(c.duration_s)+'</td>'+tokCells(c.throughput)+'<td>'+esc(c.ci_runs||0)+'</td><td>'+compactCount(c.final_context_fill)+' / '+compactCount(c.peak_context_fill)+'</td><td>'+esc(c.compaction_count||0)+'</td>'+
'<td>'+esc(c.sandbox_allocation||'-')+'</td>'+
'<td>'+esc(c.runner||'-')+'</td><td>'+relTime(c.finished_ts)+'</td></tr>';});
el.innerHTML='<table><tr><th>item</th><th>run</th><th>outcome</th><th>ci red</th><th>fallbacks</th><th>duration</th><th>tokens in / out (incl. thinking)</th><th>tok/s (incl. thinking)</th><th>ci runs</th><th>final / peak ctx</th><th>compactions</th><th>sandbox</th><th>runner</th><th>finished</th></tr>'+rows+'</table>'+
'<div class="dim" style="padding:6px 8px 0">'+compactCount(cards.length)+' finished runs, newest first · in-flight runs score without a span until they finish · ctx = context fill in tokens (issue #295: condenser readings filtered, most recently active bucket)</div>'+lost;}
function pollScorecards(){return latest('scorecards',()=>readRows('/api/scorecards'),renderScorecards,panelFailed('scorecards','scorecards'));}
function pct(v){return v==null?'-':(100*v).toFixed(1)+'%';}
function metricsRow(f){const lead=(f.factory!=null)?('<code>'+esc(f.factory)+'</code>'):'<span class="dim">(fleet)</span>';
return '<tr><td>'+lead+'</td><td>'+esc(f.runs==null?'-':f.runs)+'</td><td>'+esc(f.items==null?'-':f.items)+
'</td><td>'+esc(f.items_shipped==null?'-':f.items_shipped)+'</td><td>'+pct(f.first_pass_ci_rate)+
'</td><td>'+pct(f.verifier_pass_rate)+'</td><td>'+pct(f.park_rate)+'</td><td>'+pct(f.fail_rate)+
'</td><td>'+pct(f.escaped_defect_rate)+'</td><td>'+(f.runs_per_shipped_item==null?'-':f.runs_per_shipped_item.toFixed(2))+
'</td><td>'+fmtS(f.median_duration_s)+'</td><td>'+pct(f.pool_hit_rate)+'</td><td>'+pct(f.cold_start_rate)+'</td></tr>';}
function renderMetrics(d){const el=document.getElementById('metrics');
const m=d.metrics;if(!m){el.innerHTML='<span class="dim">no metrics'+
((d.error==null)?'':' - '+esc(d.error))+'</span>';return;}
let rows=metricsRow(m);
(d.by_factory||[]).forEach(f=>{rows+=metricsRow(f);});
el.innerHTML='<table><tr><th>version</th><th>runs</th><th>items</th><th>shipped</th>'+
'<th>first-pass CI</th><th>verifier pass</th><th>park</th><th>fail</th><th>escaped</th>'+
'<th>runs / shipped</th><th>median duration</th><th>pool hit</th><th>cold start</th></tr>'+rows+'</table>'+
'<div class="dim" style="padding:6px 8px 0">over the finished runs of the trace store · '+
esc((d.by_factory||[]).length)+' factory version(s) · pool hit / cold start over the runs that recorded a sandbox allocation (issue #328)</div>';}
function pollMetrics(){return latest('metrics',()=>readRows('/api/metrics'),renderMetrics,panelFailed('metrics','metrics'));}
// The pipelines section (issue #206): the stored definitions read from
// the list endpoint, each definition's live loop fold from its status
// read - the `now` pin keeps the elapsed times honest across the two
// hops. Every state is honest: an absent artifact, an empty list and
// loop-less traces say what they are, never a blank panel.
function renderPipelines(list,loopGroups){const el=document.getElementById('pipelines');
if(list.present===false){el.innerHTML='<span class="dim">no pipelines artifact yet - the first stored definition creates it</span>';return;}
const defs=list.pipelines||[];
if(!defs.length){el.innerHTML='<span class="dim">no pipeline definitions yet</span>';return;}
let rows=defs.map(function(p){const steps=p.steps||[];
const loops=steps.filter(function(s){return s.kind==='loop';}).length;
return '<tr><td><code>'+esc(p.name)+'</code></td><td>'+esc(steps.length)+' steps</td><td>'+esc(loops)+' loop'+(loops===1?'':'s')+'</td></tr>';}).join('');
el.innerHTML='<table><tr><th>definition</th><th>steps</th><th>loops</th></tr>'+rows+'</table>';
const live=(loopGroups||[]).flat();
if(!live.length){el.innerHTML+='<div class="dim" style="padding:6px 8px 0">no live loops in the trace store</div>';return;}
let liveRows=live.map(function(l){return '<tr><td><code>'+esc(l.pipeline)+'</code></td><td>'+esc(l.loop_name)+'</td><td>'+esc(l.item||'-')+'</td><td>'+(l.run==null?'-':'#'+esc(l.run))+'</td><td>'+esc(l.iteration)+'</td><td>'+pill(l.done?'ok':(l.status==='failed'?'bad':'warn'),l.status)+'</td><td>'+fmtS(l.elapsed_s)+'</td></tr>';}).join('');
el.innerHTML+='<div class="dim" style="padding:6px 8px 0">live loops ('+esc(live.length)+'), newest iteration deciding</div><table><tr><th>pipeline</th><th>loop</th><th>item</th><th>run</th><th>iter</th><th>status</th><th>elapsed</th></tr>'+liveRows+'</table>';}
async function readPipelines(){const list=await getJson('/api/pipelines');
const defs=list.pipelines||[];
const now=Math.floor(Date.now()/1000);
const loopGroups=await Promise.all(defs.map(function(p){return fetch('/api/pipelines/'+encodeURIComponent(p.name)+'/status?now='+now,{cache:'no-store'}).then(function(r){return r.ok?r.json():{loops:[]};});}));
return [list,loopGroups];}
async function pollPipelines(){return latest('pipelines',readPipelines,d=>renderPipelines(d[0],d[1]),panelFailed('pipelines','pipelines'));}
// The automations section (issue #1650): the `automation/` store's
// declared automations with their live state, read from the list
// endpoint - the same strictly-opt-in read GET /api/automations
// answers. Every state is honest: an absent store, an empty list and
// a failed read say what they are, never a blank panel.
function renderAutomations(d){const el=document.getElementById('automations');
if(d.present===false){el.innerHTML='<span class="dim">no automation/ store yet - run `spiral automation apply` to create it</span>';return;}
const rows=d.automations||[];
if(!rows.length){el.innerHTML='<span class="dim">no automations declared yet</span>';return;}
el.innerHTML='<table><tr><th>name</th><th>kind</th><th>enabled</th><th>owner</th><th>model source</th><th>bindings</th></tr>'+
rows.map(function(a){
 const bindings=(a.bindings||[]).map(function(b){return esc(b.target||'?');}).join(' · ')||'-';
 const enabled=a.enabled?pill('ok','on'):pill('dim','off');
 return '<tr><td><code>'+esc(a.name||'?')+'</code></td><td>'+esc(a.kind||'-')+'</td><td>'+enabled+'</td><td>'+esc(a.owner||'-')+'</td><td>'+esc(a.model_source||'-')+'</td><td>'+bindings+'</td></tr>';}).join('')+'</table>'+
'<div class="dim" style="padding:6px 8px 0">'+esc(rows.length)+' automation(s) · revision '+esc(d.revision)+' · the desktop Fleet panel edits these (spiral automation apply)</div>';}
function pollAutomations(){return latest('automations',()=>readRows('/api/automations'),renderAutomations,panelFailed('automations','automations'));}
// The provider-status view (issue #352): every configured model
// provider's live state - reachability, model count and last probe
// time - read from the providers endpoint, which probes each provider
// through the real HTTP transport. A dead provider renders as a fact,
// not a blank panel: the row stays, its pill goes red and the probe's
// error words name why. Polling rides the same cadence as the other
// panels; the server probes on read, so the page's poll is the probe.
function renderProviders(d){const el=document.getElementById('providers');
const rows=d.providers||[];
if(!rows.length){el.innerHTML='<span class="dim">no providers configured - add [[providers]] to factory/factory.toml</span>';return;}
el.innerHTML='<table><tr><th>provider</th><th>url</th><th>kind</th><th>reachable</th><th>models</th><th>last probe</th></tr>'+
rows.map(function(p){
 const reach=p.reachable?pill('ok','up'):pill('bad','down');
 const models=p.model_count==null?'-':(esc(p.model_count)+((p.models||[]).length?' <span class="dim">'+esc(p.models.join(', '))+'</span>':''));
 const probe=p.probed_at==null?'-':relTime(new Date(p.probed_at*1000).toISOString());
 return '<tr><td><code>'+esc(p.name||'?')+'</code></td><td class="dim"><code>'+esc(p.url||'-')+'</code></td><td>'+esc(p.kind||'-')+'</td><td>'+reach+'</td><td>'+models+'</td><td>'+probe+(p.error?' <span class="bad">'+esc(p.error)+'</span>':'')+'</td></tr>';}).join('')+'</table>'+
'<div class="dim" style="padding:6px 8px 0">'+esc(rows.length)+' provider(s) · reachability and model count are live probes (GET /api/providers) · the fallback chain reads the same listings</div>';}
function pollProviders(){return latest('providers',()=>readRows('/api/providers'),renderProviders,panelFailed('providers','providers'));}
function renderUsage(d){const el=document.getElementById('usage');
if(d.error){el.innerHTML='<span class="bad">'+esc(d.error)+'</span>';return;}
const rows=d.agents.concat(d.unattributed);
el.innerHTML='<table><tr><th>agent</th><th>input</th><th>cache read</th><th>cache write</th><th>output</th><th>reasoning</th><th>est. cost</th><th>unpriced tokens</th></tr>'+
rows.map(r=>'<tr><td>'+esc(r.agent==null?'unattributed':r.agent)+'</td>'+[r.input_tokens,r.cache_read_tokens,r.cache_write_tokens,r.output_tokens,r.reasoning_tokens].map(n=>'<td>'+compactCount(n)+'</td>').join('')+
'<td>'+r.cost.toFixed(2)+'</td><td>'+compactCount(r.unpriced_tokens)+'</td></tr>').join('')+'</table>';}
function pollUsage(){const q=new URLSearchParams({from:document.getElementById('usageFrom').value,to:document.getElementById('usageTo').value});
return latest('usage',()=>getJson('/api/usage?'+q),renderUsage,panelFailed('usage','usage',true));}
function initUsage(){const day=ago=>new Date(Date.now()-ago*86400000).toISOString().slice(0,10);
for(const [id,ago] of [['usageFrom',6],['usageTo',0]]){const el=document.getElementById(id);el.value=day(ago);el.addEventListener('change',pollUsage);}
pollUsage();every(pollUsage,30000);}
function renderForecast(d){const el=document.getElementById('forecast');
const when=!d.sufficient&&d.exhausted_in_seconds!==0?pill('warn','insufficient data'):d.exhausted_in_seconds===0?pill('bad','cap reached'):d.exhausted_in_seconds==null?pill('ok','not at this rate'):pill('warn','in '+fmtS(d.exhausted_in_seconds));
el.innerHTML='<table><tr><th>used / allowed this hour</th><th>runs left</th><th>runs per hour now</th><th>cap reached</th></tr><tr><td>'+esc(d.used)+' / '+esc(d.allowance)+'</td><td>'+esc(d.runs_remaining)+'</td><td>'+(d.runs_per_hour_now==null?'-':d.runs_per_hour_now.toFixed(1))+'</td><td>'+when+'</td></tr></table>'+
(d.targets.length?'<table><tr><th>repository</th><th>this hour</th><th>in the rate window</th></tr>'+d.targets.map(t=>'<tr><td>'+esc(t.repo)+'</td><td>'+esc(t.used)+'</td><td>'+esc(t.in_window)+'</td></tr>').join('')+'</table>':'')+
'<div class="dim">'+esc(d.allowance_source)+' · read '+relTime(new Date(d.built_at*1000).toISOString())+'</div>';}
function pollForecast(){return latest('forecast',()=>readRows('/api/forecast'),renderForecast,panelFailed('forecast','forecast'));}
function renderAlerts(d){const el=document.getElementById('alerts');
if(!d.alerts.length){el.innerHTML='<span class="dim">no alert rules - add [[alert]] to factory/factory.toml</span>';return;}
const state={ok:'ok',pending:'warn',firing:'bad',disabled:'warn'};
const chart=a=>'<svg width="180" height="24" viewBox="0 0 '+a.series.length+' 100" preserveAspectRatio="none" role="img" aria-label="unhealthy share over the window">'+a.series.map((s,i)=>'<rect x="'+i+'" width="1" y="'+(100-s.unhealthy_percent)+'" height="'+s.unhealthy_percent+'"></rect>').join('')+'<line x1="0" x2="'+a.series.length+'" y1="'+(100-a.fire_percent)+'" y2="'+(100-a.fire_percent)+'" stroke="red" stroke-width="2"></line></svg>';
el.innerHTML='<table><tr><th>rule</th><th>state</th><th>unhealthy now</th><th>fires at / clears at</th><th>window</th><th>losses</th><th>longest</th><th></th></tr>'+
d.alerts.map(a=>'<tr><td>'+esc(a.name)+'</td><td>'+pill(state[a.state]||'warn',a.state)+'</td><td>'+(a.series.length?a.series[a.series.length-1].unhealthy_percent.toFixed(1):'0.0')+'%</td><td>'+esc(a.fire_percent)+'% / '+esc(a.clear_percent)+'%</td><td>'+esc(a.window_minutes)+'m</td><td>'+esc(a.losses)+'</td><td>'+fmtS(a.longest_loss_seconds)+'</td><td>'+chart(a)+'</td></tr>').join('')+'</table>';}
function pollAlerts(){return latest('alerts',()=>readRows('/api/alerts'),renderAlerts,panelFailed('alerts','alerts'));}
function renderSkills(d){const el=document.getElementById('skills');
if(d.error){el.innerHTML='<span class="bad">'+esc(d.error)+'</span>';return;}
const runs=s=>s.records.slice(0,5).map(r=>'<button type="button" class="rbtn" data-timeline="'+esc(r.item)+'">'+esc(r.item)+' run '+esc(r.run)+(r.outcome==='halted'?' (halted)':'')+'</button>').join(' ');
el.innerHTML=(d.registry_error?'<div class="bad">'+esc(d.registry_error)+'</div>':'')+
'<table><tr><th>skill</th><th>invocations</th><th>halted</th><th>last used</th><th>latest runs</th></tr>'+
d.skills.map(s=>'<tr><td>'+esc(s.skill)+'</td><td>'+esc(s.invocations)+'</td><td>'+esc(s.halted)+'</td><td>'+relTime(s.last_used)+'</td><td>'+runs(s)+'</td></tr>').join('')+'</table>'+
'<div class="dim">unused: '+esc(d.unused.join(', ')||'none')+' · overlapping matches: '+esc(d.ambiguous)+'</div>';}
const SKILL_FILTERS={project:'skillProject',provider:'skillProvider',model:'skillModel',from:'skillFrom',to:'skillTo'};
function pollSkills(){const q=new URLSearchParams();
for(const [k,id] of Object.entries(SKILL_FILTERS))q.set(k,document.getElementById(id).value);
return latest('skills',()=>getJson('/api/skills?'+q),renderSkills,panelFailed('skills','skills',true));}
function initSkills(){for(const id of Object.values(SKILL_FILTERS))document.getElementById(id).addEventListener('change',pollSkills);
pollSkills();every(pollSkills,30000);}
function renderOutbox(d){const el=document.getElementById('outbox');
const c=d.counts||{};
if(!c.pending&&!c.sent&&!c.dead_letter){el.innerHTML='<span class="dim">no owner notifications queued yet</span>';return;}
let rows='';const hist=d.history||{};
Object.keys(hist).sort().forEach(item=>{const msgs=hist[item]||[];
msgs.forEach(m=>{const cls=(m.status==='sent')?'ok':((m.status==='dead_letter')?'bad':'warn');
rows+='<tr><td><code>'+esc(item)+'</code></td><td>'+esc(m.event||'')+'</td><td>'+esc(m.channel||'')+'</td>'+
'<td>'+pill(cls,esc(m.status||''))+'</td><td>'+esc(m.attempts==null?0:m.attempts)+'</td>'+
'<td>'+(m.last_error?('<span class="dim">'+esc(m.last_error)+'</span>'):'-')+'</td></tr>';});});
el.innerHTML='<div style="padding:6px 8px">pending '+pill('warn',c.pending||0)+' · sent '+
pill('ok',c.sent||0)+' · dead-letter '+pill('bad',c.dead_letter||0)+'</div>'+
(rows?'<table><tr><th>item</th><th>event</th><th>channel</th><th>state</th><th>attempts</th><th>last error</th></tr>'+rows+'</table>':'')+
'<div class="dim" style="padding:6px 8px 0">delivery history from the outbox store (issue #1594)</div>';}
function renderFactorySecretScopes(d){
 const el=document.getElementById('factorySecretScopes');if(!el)return;
 const cards=(d.profiles||[]).map(p=>{
  const down=!!p.scoped_down;
  const badge=down?'<span class="scope-badge">SCOPED DOWN · RESTRICTED</span>':'<span class="pill ok">UNRESTRICTED</span>';
  const inc=(p.scoped_in||[]).map(s=>'<code>'+esc(s)+'</code>').join(' ')||'<span class="dim">none</span>';
  const exc=(p.excluded||[]).map(s=>'<code>'+esc(s)+'</code>').join(' ')||'<span class="dim">none</span>';
  const mode=p.explicit?'explicit secrets list':'default policy: '+esc(p.default_policy||'none');
  return '<div class="card'+(down?' scope-lock':'')+'" data-profile="'+esc(p.profile)+'" data-scoped-down="'+(down?'true':'false')+'" style="padding:10px;margin:6px 0">'+
   '<div style="font-size:13px;margin-bottom:6px"><b>'+esc(p.profile)+'</b> '+badge+' <span style="font-size:12px;color:var(--dim)">'+esc(mode)+'</span></div>'+
   '<div style="font-size:12px;margin:4px 0"><b>In scope ('+(p.scoped_in||[]).length+'):</b> '+inc+'</div>'+
   '<div style="font-size:12px;margin:4px 0"><b>Excluded ('+(p.excluded||[]).length+'):</b> '+exc+'</div></div>';
 }).join('');
 el.innerHTML=cards||'<span class="dim">no agent profiles configured</span>';
}
function pollFactorySecretScopes(){return latest('factorySecretScopes',()=>getJson('/api/factory/secrets'),renderFactorySecretScopes,panelFailed('factorySecretScopes','factory secret scopes'));}
function pollOutbox(){return latest('outbox',()=>getJson('/api/outbox'),renderOutbox,panelFailed('outbox','outbox'));}
poll();
// The running-agents poll rides the lifecycle poll's backoff schedule
// (issue #260/#1709): poll() calls pollRunning() each tick, so one timer
// arms every read and no second interval runs.
pollItems();every(pollItems,5000);
pollInbox();every(pollInbox,5000);
pollQuestions();every(pollQuestions,5000);
document.getElementById('questions').addEventListener('click',function(e){
 const token=e.target&&e.target.getAttribute('data-answer');if(token)answerQuestion(token);});
document.getElementById('inbox').addEventListener('click',function(e){
 const ids=e.target&&e.target.getAttribute('data-inbox-read');if(ids)markInboxRead(ids.split(' '));});
initStageEvents();
initFailLogEvents();
initRetryEvents();
initLifecycleEvents();
initControlEvents();
initArchiveEvents();
pollScorecards();every(pollScorecards,5000);
pollMetrics();every(pollMetrics,5000);
pollFactorySecretScopes();every(pollFactorySecretScopes,10000);
pollPipelines();every(pollPipelines,5000);
pollAutomations();every(pollAutomations,5000);
pollProviders();every(pollProviders,10000);
pollOutbox();every(pollOutbox,5000);
initUsage();
initSkills();
pollForecast();every(pollForecast,30000);
pollAlerts();every(pollAlerts,30000);
every(tickTimes,5000);
initBuildCheck();
getJson('/api/health').then(h=>{if(h&&h.state)document.getElementById('state-root').textContent=h.state.mode+' state'+(h.state.root?': '+h.state.root:'');}).catch(()=>{});
</script></body></html>
"#;
