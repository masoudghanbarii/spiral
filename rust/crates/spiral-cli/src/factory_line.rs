//! spiral_cli::factory_line - `spiral factory line`, the command line's door
//! to `spiral.factory.yaml` (issue #3995): `check` reads and checks a file,
//! `schema` prints the JSON Schema it is published with; the verbs that run a
//! line stand in [`crate::line_runs`]. One JSON verdict
//! per call, as the other factory verbs answer.

use crate::line_runs;
use serde_json::json;
use spiral_core::factory_line::{check, json_schema, FILE_NAME};

const USAGE: &str = "usage: spiral factory line check [--file spiral.factory.yaml] | schema";

/// Exit codes: 0 a sound file, 1 a file with problems, 2 no answer.
pub fn run(args: &[String]) -> i32 {
    // Verbs of runs have their own flags.
    let own = args.split_first();
    if let Some(code) = own.and_then(|(verb, rest)| line_runs::run(verb, rest)) {
        return code;
    }
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["schema"] => {
            print!("{}", json_schema::text());
            0
        }
        ["check"] => check_file(FILE_NAME),
        ["check", "--file", path] => check_file(path),
        _ => {
            eprintln!("{USAGE}\n{}", line_runs::USAGE);
            2
        }
    }
}

fn check_file(path: &str) -> i32 {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) => {
            let errors = [format!("{path}: {error}")];
            println!("{}", json!({ "ok": false, "errors": errors }));
            return 2;
        }
    };
    match check::read(&text) {
        Ok(line) => {
            let steps: Vec<&str> = line.steps.iter().map(|step| step.id.as_str()).collect();
            println!(
                "{}",
                json!({ "ok": true, "name": line.name(), "steps": steps })
            );
            0
        }
        Err(problems) => {
            let errors: Vec<String> = problems.iter().map(ToString::to_string).collect();
            println!("{}", json!({ "ok": false, "errors": errors }));
            1
        }
    }
}
