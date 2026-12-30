//! Overlapping dashboard reads never paint an older answer over a newer one
//! (issue #5161).

use spiral_cli::page::PAGE;

#[test]
fn an_older_answer_or_failure_never_replaces_a_newer_one() {
    let from = PAGE.find("const shown={};").unwrap_or(PAGE.len());
    let rest = &PAGE[from..];
    let guard = &rest[..rest.find("async function getJson(").unwrap_or(0)];
    assert!(!guard.is_empty(), "page misses the order guard");
    let script = format!(
        r#"{guard}
const log=[],gates=[];
function ask(){{return latest('list',()=>new Promise((ok,no)=>gates.push({{ok,no}})),
  d=>log.push(d),e=>log.push('failed '+e));}}
(async()=>{{
  let a=ask(),b=ask();gates[1].ok('new');await b;gates[0].ok('old');await a;
  a=ask(),b=ask();gates[3].ok('newer');await b;gates[2].no('old');await a;
  a=ask(),b=ask();gates[5].no('late');await b;gates[4].ok('good');await a;
  process.stdout.write(log.join(','));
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
        "new,newer,failed late,good",
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn every_polled_list_reads_through_the_guard() {
    for list in [
        "running",
        "workitems",
        "scorecards",
        "metrics",
        "pipelines",
        "automations",
        "providers",
        "outbox",
    ] {
        assert!(PAGE.contains(&format!("latest('{list}',")), "{list}");
    }
    assert!(PAGE.contains("if(mine!==stageFetch)return;"));
}
