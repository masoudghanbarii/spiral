//! A request in flight holds its own row only (issue #5024): retry, pause or
//! resume, and archive or restore. The dashboard's own script is run by node
//! where the machine has it.

/// The page's script from `from` up to `to`.
fn part(from: &str, to: &str) -> &'static str {
    let page = spiral_cli::page::PAGE;
    let start = page.find(from).unwrap_or_default();
    let end = page.find(to).unwrap_or_default();
    page.get(start..end).unwrap_or_default()
}

const STUBS: &str = r#"
const esc=s=>String(s),pill=(c,t)=>'pill:'+t,confirm=()=>true,pollItems=()=>{};
const document={getElementById:()=>({})};
const sent=[];
const fetch=url=>new Promise(done=>sent.push({url,done:()=>done({ok:true,json:async()=>null})}));
"#;

const CHECKS: &str = r#"
const item=id=>({item:id,state:'failed'});
const cases=[
 [retryCell,id=>retryItem(id),'retrying'],
 [lifecycleCell,id=>postLifecycleAction(id,'pause'),'steering'],
];
(async()=>{const bad=[];const ok=(v,what)=>{if(!v)bad.push(what);};
for(const [cell,start,word] of cases){sent.length=0;
 const a=start('a');
 ok(cell(item('a')).includes(word),word+': a is not held');
 ok(cell(item('b')).includes('<button'),word+': a holds b');
 start('b');start('a');
 ok(sent.length===2,word+': wanted one request each, got '+sent.length);
 sent[0].done();await a;
 ok(cell(item('a')).includes('<button'),word+': a stays held');
 ok(cell(item('b')).includes(word),word+': the end of a released b');}
sent.length=0;
const a=postArchiveAction('a','archive','{}');
postArchiveAction('b','archive','{}');postArchiveAction('a','restore','{}');
ok(sent.length===2,'archive: wanted one request each, got '+sent.length);
sent[0].done();await a;
postArchiveAction('a','restore','{}');postArchiveAction('b','restore','{}');
ok(sent.length===3,'archive: only a is free again, got '+sent.length);
process.stdout.write(bad.length?bad.join('; '):'ok');})();
"#;

#[test]
fn a_request_in_flight_holds_its_own_row_only() {
    let actions = part("let timelineItem=null;", "function initRetryEvents(");
    let cells = part("const retryBusy=", "function newIdempotencyKey(");
    let archive = part("const archiveBusy=", "function initArchiveEvents(");
    assert!(
        !actions.is_empty() && !cells.is_empty() && !archive.is_empty(),
        "the page's script moved"
    );
    let script = [STUBS, cells, actions, archive, CHECKS].join("\n");
    match std::process::Command::new("node")
        .arg("-e")
        .arg(script)
        .output()
    {
        Ok(out) => assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "ok",
            "{}",
            String::from_utf8_lossy(&out.stderr)
        ),
        Err(_) => eprintln!("node is not installed: the script check was skipped"),
    }
}
