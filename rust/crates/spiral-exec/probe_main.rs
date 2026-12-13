use spiral_exec::agent::{BuilderContext, OpenCodeRunner};
use std::path::Path;
fn main() {
    let temp = Path::new("/tmp/spiral-signal-test");
    let runner = OpenCodeRunner::from_home(temp);
    runner.set_builder_context(BuilderContext {
        run: 1, repo: "masoudghanbarii/spiral".into(), issue: 145,
        event: "issues".into(), action: "opened".into(), log: "probe.log".into(),
        marker: "".into(), issue_url: None, labels: vec![], context_file: None,
    });
    let out = runner.run_build(Path::new("/"), "wt", "fake-model", "prompt", 30);
    match out {
        Ok(e) => println!("OK code={} sig={:?} term={:?} dur={}", e.code, e.terminating_signal, e.terminator, e.duration_s),
        Err(e) => println!("ERR {e:?}"),
    }
}
