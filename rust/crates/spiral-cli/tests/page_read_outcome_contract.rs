//! A failed dashboard read is never painted as an empty one (issue #5015).

use spiral_cli::page::PAGE;

#[test]
fn a_failed_read_keeps_the_last_good_rows_and_a_named_error_is_a_failure() {
    let from = PAGE.find("async function getJson(").unwrap_or(PAGE.len());
    let rest = &PAGE[from..];
    let source = &rest[..rest.find("function pollRunning(").unwrap_or(0)];
    assert!(!source.is_empty(), "page misses the read helpers");
    let script = format!(
        r#"{source}
const esc=s=>String(s);
const el={{innerHTML:'',note:'',querySelector(q){{return q==='table'&&this.innerHTML.includes('<table')?1:null;}},
  insertAdjacentHTML(_,html){{this.note=html;}}}};
global.document={{getElementById:()=>el}};
(async()=>{{
  const out=[];
  global.fetch=async()=>({{ok:true,json:async()=>({{items:[],error:'store unreadable'}})}});
  await readRows('/x').then(()=>out.push('empty'),e=>panelFailed('p','items')(e));
  out.push(el.innerHTML.includes('store unreadable'));
  el.innerHTML='<table>good</table>';
  panelFailed('p','items')(new Error('later'));
  out.push(el.innerHTML==='<table>good</table>',el.note.includes('stale'));
  global.fetch=async()=>({{ok:false,status:401}});
  await getJson('/x').catch(e=>panelFailed('p','items')(e));
  out.push(el.innerHTML.includes('sign in again'),el.innerHTML.includes('<table'));
  process.stdout.write(out.join(','));
}})();"#
    );
    let Ok(out) = std::process::Command::new("node")
        .args(["-e", &script])
        .output()
    else {
        eprintln!("node is not installed; skipping");
        return;
    };
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "true,true,true,true,false",
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn the_row_panels_treat_a_named_error_as_a_failed_read() {
    for url in ["running_agents", "workitems", "scorecards", "metrics"] {
        assert!(PAGE.contains(&format!("readRows('/api/{url}')")), "{url}");
    }
}

#[test]
fn a_failed_live_read_leaves_no_live_looking_panel() {
    let from = PAGE.find("function runningFailed(").unwrap_or(PAGE.len());
    let rest = &PAGE[from..];
    let source = &rest[..rest.find("function pollRunning(").unwrap_or(0)];
    assert!(!source.is_empty(), "page misses the failure handlers");
    let script = format!(
        r#"{source}
const seen=[],pill={{textContent:'3 running'}};
global.document={{title:'3 running',getElementById:()=>pill}};
const panelFailed=id=>()=>seen.push(id);
lifecycleFailed(new Error('x'));
process.stdout.write([pill.textContent,...seen].join(','));"#
    );
    let Ok(out) = std::process::Command::new("node")
        .args(["-e", &script])
        .output()
    else {
        eprintln!("node is not installed; skipping");
        return;
    };
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "? running,inflight,queue,runs,stream,daemon,maintenance,sources",
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
