//! The dashboard's times and its stale-build notice (issues #5143, #5041).
//! The script halves are run by node where the machine has it.

use spiral_cli::page::PAGE;
use spiral_cli::serve::{AgentDashboard, Options};
use spiral_core::app::relative_time;
use std::io::{Read, Write};
use std::net::TcpStream;

/// The page's script from the line that starts `from` up to `to`.
fn slice(from: &str, to: &str) -> &'static str {
    let start = PAGE.find(from).unwrap_or(PAGE.len());
    let rest = &PAGE[start..];
    &rest[..rest.find(to).unwrap_or(0)]
}

fn run_node(script: &str) -> Option<String> {
    let Ok(out) = std::process::Command::new("node")
        .arg("-e")
        .arg(script)
        .output()
    else {
        eprintln!("node is not installed: the script check was skipped");
        return None;
    };
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[test]
fn ages_are_bucketed_as_the_desktop_buckets_them() {
    let stamp = "2026-12-01T10:00:00Z";
    let epoch: u64 = 1_796_119_200;
    let ages = [0, 7, 8, 59, 60, 3599, 3600, 86_399, 86_400, 900_000];
    let said: Vec<String> = ages
        .iter()
        .map(
            |age| match relative_time(Some(stamp), epoch + age).as_str() {
                "now" => "now".to_string(),
                past => format!("{past} ago"),
            },
        )
        .collect();
    let script = format!(
        "{}\nconst ms=timeMs('{stamp}');process.stdout.write({ages:?}.map(a=>agoText(ms,ms+a*1000)).join('|')+'|'+agoText(ms,ms-7200000))",
        slice("const timeMs=", "function relTime"),
    );
    if let Some(out) = run_node(&script) {
        assert_eq!(out, format!("{}|in 2h", said.join("|")));
    }
}

#[test]
fn a_time_keeps_its_exact_date_and_zone_on_hover() {
    let script = format!(
        "{}\n{}\nprocess.stdout.write([relTime('2026-12-01T10:00:00+00:00'),relTime(null),relTime('<soon>')].join('\\n'))",
        slice("const esc=", "const fmtS"),
        slice("const timeMs=", "function tickTimes"),
    );
    let Ok(out) = std::process::Command::new("node")
        .env("TZ", "UTC")
        .arg("-e")
        .arg(script)
        .output()
    else {
        return;
    };
    let out = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = out.lines().collect();
    assert!(
        lines[0].starts_with("<time datetime=\"2026-12-01T10:00:00.000Z\" title=\""),
        "{out}"
    );
    for part in ["2026", "10:00:00", "UTC"] {
        assert!(lines[0].contains(part), "the hover misses {part}: {out}");
    }
    assert_eq!(&lines[1..], ["-", "&lt;soon&gt;"]);
    assert!(!PAGE.contains("shortIso("), "one path renders times");
}

#[test]
fn the_maintenance_pass_is_dated_from_its_epoch_milliseconds() {
    let script = format!(
        "{}\n{}\nconst lp={{started_ms:1796119200000}};\n{}\nprocess.stdout.write(started)",
        slice("const esc=", "const fmtS"),
        slice("const timeMs=", "function tickTimes"),
        slice("const started=lp?", "\n"),
    );
    if let Some(out) = run_node(&script) {
        assert!(
            out.starts_with("<time datetime=\"2026-12-01T10:00:00.000Z\""),
            "{out}"
        );
    }
}

/// Stubs for the page's build check: each `fetch` waits to be answered.
const STUBS: &str = r#"
const els={};const el=id=>els[id]=els[id]||{style:{},value:'',textContent:'',on:{},
addEventListener(k,f){this.on[k]=f;},getAttribute(){return 'client/aaa';}};
const document={getElementById:el,querySelector:()=>el('meta')};
const window={addEventListener(){}};let reloads=0;const location={reload(){reloads++;}};
const setInterval=()=>0;const waiting=[];let timelineItem=null;
const fetch=()=>new Promise((res,rej)=>waiting.push({res,rej}));
const reply=v=>({ok:true,json:async()=>({version:v})});
const login={ok:true,json:async()=>{throw new SyntaxError('<html>');}};
const tick=()=>new Promise(r=>setTimeout(r,0));
const seen=()=>console.log([el('buildbar').style.display==='none'?'hidden':el('buildMsg').textContent,reloads].join(' #'));
async function answer(r){checkBuild();waiting.pop().res(r);await tick();seen();}
"#;

const SCENARIO: &str = r#"
(async()=>{initBuildCheck();waiting.pop().res(reply('client/aaa'));await tick();seen();
checkBuild();waiting.pop().rej('down');await tick();seen();
await answer(reply('client/bbb'));
await answer(login);
checkBuild();checkBuild();const[slow,fast]=waiting.splice(0);
fast.res(reply('client/ccc'));await tick();slow.res(reply('client/aaa'));await tick();seen();
timelineItem='x';el('timelineFollowUp').value='half a thought';el('buildReload').on.click();seen();
el('timelineFollowUp').value='';el('buildReload').on.click();seen();
el('buildDismiss').on.click();seen();
await answer(reply('client/ccc'));
await answer(reply('client/ddd'));
})();
"#;

#[test]
fn a_new_build_is_offered_and_only_a_click_reloads() {
    let block = slice("const isBuild=", "function schedulePoll");
    let Some(out) = run_node(&format!("{STUBS}\n{block}\n{SCENARIO}")) else {
        return;
    };
    let stale = "the server has a new dashboard build - this page is out of date";
    let declined =
        "reload declined: the follow-up box holds an unsent draft - send or clear it, then reload";
    let expected = [
        "hidden #0".to_string(),
        "could not check for a new dashboard build (down) #0".to_string(),
        format!("{stale} #0"),
        format!("{stale} #0"),
        format!("{stale} #0"),
        format!("{declined} #0"),
        format!("{declined} #1"),
        "hidden #1".to_string(),
        "hidden #1".to_string(),
        format!("{stale} #1"),
    ];
    // The mocked reload leaves the page up, so the words stay until the next draw.
    let got: Vec<&str> = out.lines().collect();
    assert_eq!(got, expected);
    assert_eq!(PAGE.matches("location.reload").count(), 1);
}

#[test]
fn the_served_page_carries_the_stamp_the_api_reports() -> Result<(), Box<dyn std::error::Error>> {
    let home = std::env::temp_dir().join(format!("spiral-build-{}", std::process::id()));
    let options = Options {
        port: 0,
        bind: "127.0.0.1".to_string(),
        ledger: String::new(),
        logs_dir: String::new(),
        daemon_log: String::new(),
        daemon_dir: String::new(),
        daemon_dir_hint: String::new(),
        home: home.display().to_string(),
        client_dir: String::new(),
        auth_token: String::new(),
        observability: String::new(),
        requested_port: 0,
        factory_root: String::new(),
    };
    let dashboard = AgentDashboard::new("127.0.0.1", 0, options).map_err(|e| format!("{e:?}"))?;
    let port = dashboard.listener.local_addr()?.port();
    std::thread::spawn(move || dashboard.serve_forever());
    let get = |path: &str| -> std::io::Result<String> {
        let mut stream = TcpStream::connect(("127.0.0.1", port))?;
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
        )?;
        let mut raw = String::new();
        stream.read_to_string(&mut raw)?;
        Ok(raw)
    };
    let api = get("/api/client")?;
    let body = api.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
    let version = serde_json::from_str::<serde_json::Value>(body)?["version"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(version.starts_with("client/"), "{version}");
    let page = get("/")?;
    let meta = format!("<meta name=\"spiral-client\" content=\"{version}\">");
    assert!(page.contains(&meta), "the page misses {meta}");
    Ok(())
}
