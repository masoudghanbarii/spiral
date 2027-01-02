//! Blocks for any service (issue #3997): a request, a webhook that goes out,
//! and a tool of an MCP server.

use serde_json::{json, Value};
use spiral_core::factory_line::engine::Outcome;
use spiral_core::redact::redact;

use super::hands::{refused, Desk, Sent};
use super::Trouble;
use crate::connect::http::Request;
use crate::mcp;

/// The most of an answer that a run remembers.
const ANSWER: usize = 20_000;

impl Desk<'_> {
    pub(super) fn rest(&self) -> Result<Outcome, Trouble> {
        let scope = ("rest", "rest-call");
        let word = self.work.step.text("method").unwrap_or("GET");
        let methods = ["GET", "POST", "PUT", "PATCH", "DELETE"];
        let method = methods.into_iter().find(|one| *one == word);
        let method = method.ok_or_else(|| Trouble::for_good(format!("No method `{word}`.")))?;
        let path = self.path()?;
        let body = self.json("body")?.map(|body| body.to_string());
        let go = || -> Sent<Outcome> {
            let request = Request {
                method,
                url: path.to_string(),
                headers: Vec::new(),
                body: body.clone(),
            };
            let answer = self.ask(scope, request)?;
            if !answer.ok() {
                return Err((answer.status >= 500, refused(scope.0, &answer)));
            }
            (self.work.note)(scope.0, scope.1, &format!("{method} {path}"));
            let mut out = self.outcome("rest");
            out.values
                .insert("status".into(), answer.status.to_string());
            out.values.insert("answer".into(), short(&answer.body));
            Ok(out)
        };
        // To read twice does no harm.
        match method {
            "GET" => go().map_err(|(_, why)| why),
            _ => self.once(go),
        }
    }

    pub(super) fn webhook(&self) -> Result<Outcome, Trouble> {
        let scope = ("webhook-out", "webhook-send");
        let path = self.path()?;
        let name = self.text("name").unwrap_or_default();
        let about = self.work.about;
        // The receiver knows a second copy by it.
        let delivery = format!("{}-{}-{}", about.id, self.work.step.id, self.work.round);
        let body = json!({
            "event": name,
            "delivery": delivery,
            "message": self.text("message").unwrap_or_default(),
            "run": about.id,
            "line": about.line,
            "item": about.item,
            "url": self.value("url"),
        });
        self.once(|| {
            let request = Request {
                method: "POST",
                url: path.to_string(),
                headers: vec![
                    ("X-Spiral-Event".into(), name.clone()),
                    ("X-Spiral-Delivery".into(), delivery.clone()),
                ],
                body: Some(body.to_string()),
            };
            let answer = self.ask(scope, request)?;
            if !answer.ok() {
                return Err((answer.status >= 500, refused(scope.0, &answer)));
            }
            (self.work.note)(scope.0, scope.1, &format!("send `{name}`"));
            Ok(self.outcome("webhook-out"))
        })
    }

    pub(super) fn mcp(&self) -> Result<Outcome, Trouble> {
        let word = |field: &str| self.work.step.text(field).unwrap_or("");
        let (server, tool) = (word("server"), word("tool"));
        let input = self.json("input")?.unwrap_or_else(|| json!({}));
        if !input.is_object() {
            return Err(Trouble::for_good("`input` is not a JSON object."));
        }
        let connector = &self.hands.connector;
        let known = mcp::servers(connector.home()).map_err(Trouble::for_good)?;
        let Some(known) = known.get(server) else {
            let why = format!("There is no MCP server `{server}` in mcp.toml.");
            return Err(Trouble::for_good(why));
        };
        let answer = self.once(|| {
            self.may("mcp", "mcp-call").map_err(|why| (false, why))?;
            let dir = self.tree().map_err(|why| (false, why))?.dir;
            let call = mcp::Call {
                server: (server, known),
                dir: &dir,
                tool,
                input: &input,
                stop: self.work.stop,
            };
            let answer = call.run(connector);
            let answer = answer.map_err(|(sent, why)| (sent, Trouble::for_good(redact(&why))))?;
            (self.work.note)("mcp", "mcp-call", &format!("call {tool} of {server}"));
            let mut out = self.outcome("mcp");
            out.values.insert("answer".into(), short(&answer));
            Ok(out)
        })?;
        Ok(answer)
    }

    /// The path of a request, as it stands in the file.
    fn path(&self) -> Result<&str, Trouble> {
        let path = self.work.step.text("path").unwrap_or("");
        let fits = path.starts_with('/') && !path.contains(char::is_whitespace);
        match fits {
            true => Ok(path),
            false => Err(Trouble::for_good(
                "`path` starts with `/` and has no spaces.",
            )),
        }
    }

    /// A field of JSON. What other steps recorded goes into its texts after it
    /// was read, so their words stay words.
    fn json(&self, field: &str) -> Result<Option<Value>, Trouble> {
        let Some(text) = self.work.step.text(field) else {
            return Ok(None);
        };
        let mut value: Value = serde_json::from_str(text)
            .map_err(|error| Trouble::for_good(format!("`{field}` is not JSON: {error}")))?;
        self.fill(&mut value);
        Ok(Some(value))
    }

    fn fill(&self, value: &mut Value) {
        match value {
            Value::String(text) => *text = self.work.run.filled(text),
            Value::Array(all) => all.iter_mut().for_each(|one| self.fill(one)),
            Value::Object(all) => all.values_mut().for_each(|one| self.fill(one)),
            _ => {}
        }
    }
}

fn short(text: &str) -> String {
    let mut text = redact(text.trim());
    if let Some((cut, _)) = text.char_indices().nth(ANSWER) {
        text.truncate(cut);
    }
    text
}
