//! spiral_script — the embedded JavaScript-subset interpreter for
//! script automation steps, and its bundled runner SDK (issue #201).
//!
//! The factory's automations gain a `script` step kind
//! ([`spiral_core::pipeline::PipelineStep`] with `kind: "script"`):
//! a short JavaScript program the runner executes in-process — no
//! child process, no network reach the script cannot earn through
//! the SDK (ADR-0001 D2: effects live at the runner's edge, and the
//! interpreter is the runner's inner seam). Three layers:
//!
//! - [`lexer`] + [`parser`]: the dialect's token stream and syntax
//!   tree. The dialect is deliberately small — declarations, the
//!   classic `for` and `while` loops, `if`/`else`, `return`,
//!   `break`/`continue`, the operators with JavaScript's coercions,
//!   object and array literals, the `Math`/`JSON` helpers and the
//!   conversion builtins. No user functions, no template literals, no
//!   regular expressions, no `this`, no prototypes: the scripts run
//!   minutes at most inside one pipeline step, and every dialect
//!   narrowness is a loud parse error, never a silent reinterpretation.
//! - [`eval`]: the tree-walking evaluator. Every input the literal
//!   resolver substituted is a plain value in the global scope; every
//!   `spiral.*` call forwards to the [`eval::ScriptHost`] seam the
//!   runner implements (queue inspection, work-item reads, note and
//!   metrics spans, verdicts, park and retry requests) and costs one
//!   operation from the run's budget; the wall clock is consulted at
//!   every statement boundary. A script cannot hang and cannot spend
//!   past its budget.
//! - [`value`]: the JavaScript value enum, with the JSON conversions
//!   the host's answers and the span attrs move through.
//!
//! The permission model lives at the seam: the host checks every
//! operation against the action catalog before it acts, so a
//! permission the invoking task lacks denies the op loudly (the
//! trace holds the denial; the script ends with an error). The
//! interpreter never grants what the host did not.

pub mod eval;
pub mod lexer;
pub mod parser;
pub mod value;

// The SDK surface at the root: the seam, the driver, the values and
// the dialect's front door, so a host imports `spiral_script` alone.
pub use eval::{run, BudgetReason, OpError, Outcome, RunResult, ScriptHost};
pub use lexer::{lex, LexError};
pub use parser::{parse, ParseError, Stmt};
pub use value::{from_json, to_json, JsValue};
