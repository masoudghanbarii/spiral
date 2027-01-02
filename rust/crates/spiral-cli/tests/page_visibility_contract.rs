//! A hidden dashboard asks the server for nothing, and one that returns reads
//! at once (issue #5919).

use spiral_cli::page::PAGE;

#[test]
fn a_hidden_page_stops_polling_and_reads_at_once_on_return() {
    let from = PAGE.find("function schedulePoll(){").unwrap_or(PAGE.len());
    let rest = &PAGE[from..];
    let end = "document.addEventListener('visibilitychange',visibilityChanged);";
    let owner = &rest[..rest.find(end).unwrap_or(0)];
    assert!(!owner.is_empty(), "page misses the polling owner");
    let script = format!(
        r#"const document={{}},timers=new Map(),log=[];let next=1;
const setInterval=f=>{{timers.set(next,f);return next++;}},setTimeout=setInterval;
const clearInterval=id=>timers.delete(id),clearTimeout=clearInterval;
let pollTimer=null,pollTerminal=false,pollDelayMs=5000,activityTimer=null,timelineItem=null;
const poll=()=>{{log.push('runs');schedulePoll();}},loadActivity=()=>log.push('calls');
{owner}
const state=()=>log.splice(0).join('+')+'/'+timers.size;
const out=[];
every(()=>log.push('list'),5000);schedulePoll();out.push(state());
document.visibilityState='hidden';visibilityChanged();
schedulePoll();every(()=>log.push('late'),9);out.push(state());
document.visibilityState='visible';timelineItem='x';visibilityChanged();out.push(state());
process.stdout.write(out.join(' '));"#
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
        "/2 /0 runs+calls+list+late/3",
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn every_timed_read_has_one_owner() {
    assert_eq!(PAGE.matches("setInterval(").count(), 1);
    assert!(PAGE.contains("if(!ended&&!pageHidden())activityTimer="));
}
