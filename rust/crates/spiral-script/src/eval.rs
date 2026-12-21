//! spiral_script::eval — the interpreter's evaluator (issue #201).
//!
//! A tree-walking evaluator over the parsed statements: block
//! scopes, the `for`/`while` loops with `break`/`continue`, ternaries
//! and the short-circuit logics, member/index read and write, the
//! builtins (`Number`, `String`, `Boolean`, `Math`, `JSON`), and the
//! SDK: every `spiral.*` call forwards to the host seam and costs
//! one operation from the run budget.
//!
//! Budget discipline: the wall clock is consulted at every statement
//! boundary and every loop turn, the operation counter before every
//! SDK call — a script that misbehaves hits its ceiling and the run
//! ends `Budget` (never a hang, never a silent half-effect).

use crate::parser::{Binop, Expr, Logic, Stmt, Unop};
use crate::value::{from_json, to_json, HostRef, JsValue};
use spiral_core::pipeline::ScriptBudget;
use std::collections::BTreeMap;

#[cfg(test)]
mod tests;

/// The SDK seam the interpreter's `spiral.*` calls forward to. The
/// host implements it over the factory's real abilities (the trace
/// store, the action catalog's permission checks); tests implement
/// it over fakes. One method per op the dialect names — the host is
/// where every permission check happens (issue #201).
pub trait ScriptHost {
    /// The queue's item list, oldest first: every work item's key
    /// and the state each one folded to.
    fn queue(&mut self) -> Result<JsValue, OpError>;
    /// One work item's full view by key (`null` for an unknown key —
    /// the script reads what it needs to react).
    fn item(&mut self, key: &str) -> Result<JsValue, OpError>;
    /// Append one note span to the run's trace: the script's
    /// observation, recorded.
    fn note(&mut self, message: &str) -> Result<JsValue, OpError>;
    /// Append a metrics span: the script's numbers for the scorecard
    /// to read.
    fn metrics(&mut self, values: &JsValue) -> Result<JsValue, OpError>;
    /// Submit a verdict for one work item.
    fn verdict(&mut self, key: &str, overall: &str, note: &str) -> Result<JsValue, OpError>;
    /// Request one work item's park, with the reason.
    fn park(&mut self, key: &str, reason: &str) -> Result<JsValue, OpError>;
    /// Request one work item's retry, with the reason.
    fn retry(&mut self, key: &str, reason: &str) -> Result<JsValue, OpError>;
}

/// One op's failure, with whether a permission check denied it (the
/// trace holds the host's `action_denied` span) or the op itself
/// failed. Either ends the script with an error — never a silently
/// skipped side effect.
#[derive(Debug, Clone, PartialEq)]
pub struct OpError {
    /// Whether the host's permission check denied the op.
    pub denied: bool,
    /// The message.
    pub message: String,
}

impl OpError {
    /// A denied op.
    pub fn denied(message: impl Into<String>) -> Self {
        OpError {
            denied: true,
            message: message.into(),
        }
    }

    /// A failed op (permitted, but the work did not go through).
    pub fn failed(message: impl Into<String>) -> Self {
        OpError {
            denied: false,
            message: message.into(),
        }
    }
}

/// A script run's ending.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// The script ran to its end (or returned); the value is the
    /// `return` expression's, or `undefined`.
    Finished(JsValue),
    /// The script failed: a reference, type or host error.
    Error(String),
    /// The run hit its ceiling.
    Budget(BudgetReason),
}

/// Which ceiling a budget ending hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetReason {
    /// The wall clock.
    Seconds,
    /// The operation budget.
    Operations,
}

/// The whole run's result: the outcome and the SDK operations used.
#[derive(Debug, Clone, PartialEq)]
pub struct RunResult {
    /// How the run ended.
    pub outcome: Outcome,
    /// The SDK operations the script attempted (denied or not — a
    /// denied call counts: it consumed the attempt).
    pub ops_used: u32,
}

/// A one-segment step of an assignment's lvalue path: a named
/// property or an already-evaluated index.
enum Seg {
    /// `.name`
    Prop(String),
    /// `[index]` with the index's value in hand.
    Index(JsValue),
}

/// Run one program under the envelope and return the result. `now_s`
/// is the wall clock (a comparable `f64` of seconds); `budget` the
/// run's ceilings (`None` rejects every `spiral.*` call: a script
/// without a granted budget calls no SDK op).
pub fn run(
    program: &[Stmt],
    host: &mut dyn ScriptHost,
    inputs: BTreeMap<String, JsValue>,
    budget: Option<ScriptBudget>,
    now_s: impl Fn() -> f64,
) -> RunResult {
    let start_s = now_s();
    let mut driver = Driver {
        host,
        now_s: Box::new(now_s),
        budget,
        start_s,
        ops_used: 0,
        loop_depth: 0,
        returned: None,
    };
    let outcome = match driver.program(program, inputs) {
        Ok(value) => Outcome::Finished(value),
        Err(outcome) => outcome,
    };
    RunResult {
        outcome,
        ops_used: driver.ops_used,
    }
}

/// The evaluator: one run's state.
struct Driver<'h, 'c> {
    host: &'h mut dyn ScriptHost,
    /// The wall clock, as a comparable seconds value.
    now_s: Box<dyn Fn() -> f64 + 'c>,
    /// The run's ceilings.
    budget: Option<ScriptBudget>,
    /// The entry tick, the elapsed time's origin.
    start_s: f64,
    /// The SDK operations attempted so far.
    ops_used: u32,
    /// How many loops enclose the current statement (`break` and
    /// `continue` need one).
    loop_depth: usize,
    /// The top-level `return`'s value, carried to the driver's end.
    returned: Option<JsValue>,
}

/// The loop-flow stop one statement leaves behind (`return` unwinds
/// through every block; the value rests on the driver).
enum Stop {
    /// Carry on.
    None,
    /// `break`: the innermost loop exits.
    Break,
    /// `continue`: the innermost loop's next turn.
    Continue,
    /// `return`: unwind out of every block.
    Return,
}

impl<'h, 'c> Driver<'h, 'c> {
    fn elapsed(&mut self) -> f64 {
        (self.now_s)() - self.start_s
    }

    /// The wall-clock tick: called at every statement boundary and
    /// every loop turn.
    fn tick(&mut self) -> Result<(), Outcome> {
        if let Some(budget) = self.budget {
            if self.elapsed() >= budget.seconds {
                return Err(Outcome::Budget(BudgetReason::Seconds));
            }
        }
        Ok(())
    }

    fn program(
        &mut self,
        statements: &[Stmt],
        inputs: BTreeMap<String, JsValue>,
    ) -> Result<JsValue, Outcome> {
        // The global scope: the resolved inputs, then the SDK object
        // and the builtins seed it. An input named `Math` or
        // `spiral` shadows nothing on purpose: the SDK's names are
        // reserved for the SDK (the validator names them, the
        // seeding overwrites).
        let mut bindings = BTreeMap::new();
        for (name, value) in inputs {
            bindings.insert(name, value);
        }
        bindings.insert("spiral".into(), JsValue::Host(HostRef::Spiral));
        bindings.insert("Math".into(), JsValue::Host(HostRef::Math));
        bindings.insert("JSON".into(), JsValue::Host(HostRef::Json));
        for name in ["Number", "String", "Boolean"] {
            bindings.insert(name.into(), JsValue::Host(HostRef::Builtin));
        }
        let mut world = World {
            scopes: vec![Scope {
                bindings: bindings
                    .into_iter()
                    .map(|(name, value)| (name, Binding::Declared(value)))
                    .collect(),
            }],
        };
        for statement in statements {
            self.tick()?;
            match self.statement(&mut world, statement)? {
                Stop::None => {}
                Stop::Return => return Ok(self.returned.take().unwrap_or(JsValue::Undefined)),
                Stop::Break => {
                    return Err(Outcome::Error(
                        "a top-level break is outside every loop".into(),
                    ))
                }
                Stop::Continue => {
                    return Err(Outcome::Error(
                        "a top-level continue is outside every loop".into(),
                    ))
                }
            }
        }
        Ok(JsValue::Undefined)
    }

    /// One statement's effect, with the loop-flow stop it may leave.
    fn statement(&mut self, world: &mut World, statement: &Stmt) -> Result<Stop, Outcome> {
        self.tick()?;
        match statement {
            Stmt::Var { name, init } => {
                let value = match init {
                    Some(expr) => self.expression(world, expr)?,
                    None => JsValue::Undefined,
                };
                world.declare(name, value);
                Ok(Stop::None)
            }
            Stmt::Expr(expr) => {
                self.expression(world, expr)?;
                Ok(Stop::None)
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
            } => {
                if self.expression(world, cond)?.truthy() {
                    self.block(world, then_body)
                } else {
                    match else_body {
                        Some(else_body) => self.block(world, else_body),
                        None => Ok(Stop::None),
                    }
                }
            }
            Stmt::While { cond, body } => {
                self.enter_loop();
                let mut stop = Stop::None;
                while self.expression(world, cond)?.truthy() {
                    self.tick()?;
                    match self.block(world, body)? {
                        Stop::None => {}
                        Stop::Break => break,
                        Stop::Continue => {}
                        flowing @ Stop::Return => {
                            stop = flowing;
                            break;
                        }
                    }
                }
                self.leave_loop();
                Ok(stop)
            }
            Stmt::For {
                init,
                cond,
                update,
                body,
            } => {
                // The init clause's name lives in the loop's own
                // scope; each body turn opens its scope inside it.
                world.push_scope();
                let result = self.for_loop(world, init, cond, update, body);
                world.pop_scope();
                result
            }
            Stmt::Return(expr) => {
                let value = match expr {
                    Some(expr) => self.expression(world, expr)?,
                    None => JsValue::Undefined,
                };
                self.returned = Some(value);
                Ok(Stop::Return)
            }
            Stmt::Break => {
                if self.loop_depth == 0 {
                    return Err(Outcome::Error("a break is outside every loop".into()));
                }
                Ok(Stop::Break)
            }
            Stmt::Continue => {
                if self.loop_depth == 0 {
                    return Err(Outcome::Error("a continue is outside every loop".into()));
                }
                Ok(Stop::Continue)
            }
            Stmt::Block(body) => self.block(world, body),
        }
    }

    fn for_loop(
        &mut self,
        world: &mut World,
        init: &Option<Box<Stmt>>,
        cond: &Option<Expr>,
        update: &Option<Expr>,
        body: &[Stmt],
    ) -> Result<Stop, Outcome> {
        if let Some(init) = init {
            match self.statement(world, init)? {
                Stop::None => {}
                flowing => return Ok(flowing),
            }
        }
        self.enter_loop();
        let mut stop = Stop::None;
        loop {
            if let Some(cond) = cond {
                if !self.expression(world, cond)?.truthy() {
                    break;
                }
            }
            self.tick()?;
            match self.block(world, body)? {
                Stop::None => {}
                Stop::Break => break,
                Stop::Continue => {}
                flowing @ Stop::Return => {
                    stop = flowing;
                    break;
                }
            }
            if let Some(update) = update {
                self.expression(world, update)?;
            }
        }
        self.leave_loop();
        Ok(stop)
    }

    fn enter_loop(&mut self) {
        self.loop_depth += 1;
    }

    fn leave_loop(&mut self) {
        self.loop_depth -= 1;
    }

    /// A block's statements in a scope of their own.
    fn block(&mut self, world: &mut World, body: &[Stmt]) -> Result<Stop, Outcome> {
        world.push_scope();
        let mut stop = Stop::None;
        for statement in body {
            match self.statement(world, statement)? {
                Stop::None => {}
                flowing => {
                    stop = flowing;
                    break;
                }
            }
        }
        world.pop_scope();
        Ok(stop)
    }

    /// One expression's value.
    fn expression(&mut self, world: &mut World, expr: &Expr) -> Result<JsValue, Outcome> {
        match expr {
            Expr::Num(n) => Ok(JsValue::Num(*n)),
            Expr::Str(text) => Ok(JsValue::Str(text.clone())),
            Expr::Bool(b) => Ok(JsValue::Bool(*b)),
            Expr::Null => Ok(JsValue::Null),
            Expr::Undefined => Ok(JsValue::Undefined),
            Expr::Array(items) => {
                let mut values = Vec::with_capacity(items.len());
                for item in items {
                    values.push(self.expression(world, item)?);
                }
                Ok(JsValue::Arr(values))
            }
            Expr::Object(pairs) => {
                let mut object = Vec::with_capacity(pairs.len());
                for (key, value) in pairs {
                    object.push((key.clone(), self.expression(world, value)?));
                }
                Ok(JsValue::Obj(object))
            }
            Expr::Ident(name) => Ok(world
                .lookup(name)
                .and_then(Binding::value)
                .cloned()
                .unwrap_or(JsValue::Undefined)),
            Expr::Member(target, name) => {
                let value = self.expression(world, target)?;
                Ok(value.property(name))
            }
            Expr::Index(target, index) => {
                let value = self.expression(world, target)?;
                let index = self.expression(world, index)?;
                Ok(value.index(&index))
            }
            Expr::Call(callee, args) => self.call(world, callee, args),
            Expr::Unary(unop, operand) => {
                let value = self.expression(world, operand)?;
                match unop {
                    Unop::Not => Ok(JsValue::Bool(!value.truthy())),
                    Unop::Negate => Ok(JsValue::Num(-value.to_number())),
                    Unop::Plus => Ok(JsValue::Num(value.to_number())),
                }
            }
            Expr::Logical(logic, left, right) => {
                let left_value = self.expression(world, left)?;
                match logic {
                    Logic::And => {
                        if left_value.truthy() {
                            self.expression(world, right)
                        } else {
                            Ok(left_value)
                        }
                    }
                    Logic::Or => {
                        if left_value.truthy() {
                            Ok(left_value)
                        } else {
                            self.expression(world, right)
                        }
                    }
                }
            }
            Expr::Ternary(cond, then_expr, else_expr) => {
                if self.expression(world, cond)?.truthy() {
                    self.expression(world, then_expr)
                } else {
                    self.expression(world, else_expr)
                }
            }
            Expr::Binary(binop, left, right) => {
                let left = self.expression(world, left)?;
                let right = self.expression(world, right)?;
                binary(*binop, left, right).map_err(Outcome::Error)
            }
            Expr::Assign(target, value) => self.assign(world, target, value),
        }
    }

    /// One assignment: the RHS first, then the write through the
    /// lvalue path (a name, or a chain rooted at a name).
    fn assign(
        &mut self,
        world: &mut World,
        target: &Expr,
        value_expr: &Expr,
    ) -> Result<JsValue, Outcome> {
        // The value first, then the write through the path (the
        // index expressions evaluate after the value, in path
        // order).
        let value = self.expression(world, value_expr)?;
        let mut segments: Vec<PathSeg> = Vec::new();
        let root = collect_path(target, &mut segments).ok_or_else(|| {
            Outcome::Error(
                "an assignment needs a name-rooted target (a name, or member and index \
                 accesses off a name)"
                    .into(),
            )
        })?;
        let segs: Vec<Seg> = segments
            .into_iter()
            .map(|seg| match seg {
                PathSeg::Prop(name) => Ok(Seg::Prop(name)),
                PathSeg::Index(expr) => Ok(Seg::Index(self.expression(world, &expr)?)),
            })
            .collect::<Result<_, _>>()?;
        match world.assign(&root, segs, value.clone()) {
            Ok(()) => Ok(value),
            Err(reason) => Err(Outcome::Error(reason)),
        }
    }

    /// One call: the SDK (`spiral.*`), the Math helpers, the JSON
    /// helpers, the conversions — or the error a non-name.
    fn call(
        &mut self,
        world: &mut World,
        callee: &Expr,
        args: &[Expr],
    ) -> Result<JsValue, Outcome> {
        // The arguments evaluate in order, before the call.
        let mut values = Vec::with_capacity(args.len());
        for arg in args {
            values.push(self.expression(world, arg)?);
        }
        match callee {
            Expr::Ident(name) => Self::global_call(world, name, &values).map_err(Outcome::Error),
            Expr::Member(target, method) => {
                let target_value = self.expression(world, target)?;
                match target_value {
                    JsValue::Host(HostRef::Spiral) => self.spiral_call(method, &values),
                    JsValue::Host(HostRef::Math) => {
                        math_call(method, &values).map_err(Outcome::Error)
                    }
                    JsValue::Host(HostRef::Json) => {
                        json_call(method, &values).map_err(Outcome::Error)
                    }
                    // Builtins carry no dotted members: `Number.x()`
                    // is not a script, and a host object is not data.
                    JsValue::Host(other) => Err(Outcome::Error(format!(
                        "{method:?} is not a member of a builtin; the dialect's member \
                         calls are spiral.*, Math.* and JSON.* (found {other:?})"
                    ))),
                    other => Err(Outcome::Error(format!(
                        "the dialect's data values carry no methods (property {method:?} \
                         of {:?}); pass values through spiral.* instead",
                        other.to_string_spelling()
                    ))),
                }
            }
            _ => Err(Outcome::Error(
                "a call needs a name or a dotted name as its callee".into(),
            )),
        }
    }

    /// The conversion builtins' calls (`Number`, `String`,
    /// `Boolean`); a name the script itself declared shadows them,
    /// and shadows are not callable.
    fn global_call(world: &World, name: &str, args: &[JsValue]) -> Result<JsValue, String> {
        match world.lookup(name).and_then(Binding::value) {
            Some(JsValue::Host(HostRef::Builtin)) => match name {
                "Number" => Ok(JsValue::Num(
                    args.first().map(JsValue::to_number).unwrap_or(0.0),
                )),
                "String" => Ok(JsValue::Str(
                    args.first()
                        .map(JsValue::to_string_spelling)
                        .unwrap_or_default(),
                )),
                "Boolean" => Ok(JsValue::Bool(
                    args.first().map(JsValue::truthy).unwrap_or(false),
                )),
                other => Err(format!("the builtin {other:?} is not callable")),
            },
            Some(_) => Err(format!(
                "{name:?} is not a function (a script-declared name is data, not a call)"
            )),
            None => Err(format!(
                "{name:?} is not defined; the dialect's calls are spiral.*, Math.*, \
                 JSON.* and the builtins Number, String, Boolean"
            )),
        }
    }

    /// The SDK's dispatch: every op forwards to the host seam, every
    /// attempt counts against the operation budget.
    fn spiral_call(&mut self, method: &str, args: &[JsValue]) -> Result<JsValue, Outcome> {
        let Some(budget) = self.budget else {
            return Err(Outcome::Error(
                "no operation budget was granted; a script cannot call spiral.*".into(),
            ));
        };
        self.ops_used += 1;
        if self.ops_used > budget.operations {
            return Err(Outcome::Budget(BudgetReason::Operations));
        }
        let text = |index: usize| -> Result<String, Outcome> {
            match args.get(index) {
                Some(JsValue::Str(text)) => Ok(text.clone()),
                Some(other) => Err(Outcome::Error(format!(
                    "spiral.{method}'s argument {} needs a string, found {:?}",
                    index + 1,
                    other.to_string_spelling()
                ))),
                None => Err(Outcome::Error(format!(
                    "spiral.{method}'s argument {} is missing",
                    index + 1
                ))),
            }
        };
        match method {
            "queue" => self.host.queue().map_err(host_error),
            "item" => {
                let key = text(0)?;
                self.host.item(&key).map_err(host_error)
            }
            "note" => {
                let message = text(0)?;
                self.host.note(&message).map_err(host_error)
            }
            "metrics" => {
                let Some(values) = args.first() else {
                    return Err(Outcome::Error(
                        "spiral.metrics' argument is missing (an object of the numbers \
                         to record)"
                            .into(),
                    ));
                };
                self.host.metrics(values).map_err(host_error)
            }
            "verdict" => {
                let key = text(0)?;
                let overall = text(1)?;
                let note = args
                    .get(2)
                    .map(JsValue::to_string_spelling)
                    .unwrap_or_default();
                self.host.verdict(&key, &overall, &note).map_err(host_error)
            }
            "park" => {
                let key = text(0)?;
                let reason = args
                    .get(1)
                    .map(JsValue::to_string_spelling)
                    .unwrap_or_default();
                self.host.park(&key, &reason).map_err(host_error)
            }
            "retry" => {
                let key = text(0)?;
                let reason = args
                    .get(1)
                    .map(JsValue::to_string_spelling)
                    .unwrap_or_default();
                self.host.retry(&key, &reason).map_err(host_error)
            }
            other => Err(Outcome::Error(format!(
                "spiral.{other:?} is not an SDK operation; the bundled SDK is queue, \
                 item, note, metrics, verdict, park and retry"
            ))),
        }
    }
}

/// The host's error as the evaluator's Outcome (the message already
/// carries the denotation the trace stamped).
fn host_error(error: OpError) -> Outcome {
    let who = if error.denied { "denied" } else { "failed" };
    Outcome::Error(format!("spiral op {who}: {}", error.message))
}

/// The arithmetic and comparison operators' application.
fn binary(binop: Binop, left: JsValue, right: JsValue) -> Result<JsValue, String> {
    Ok(match binop {
        Binop::Add => {
            // JavaScript's rule: one string side concatenates; two
            // non-strings coerce through numbers.
            if matches!(left, JsValue::Str(_)) || matches!(right, JsValue::Str(_)) {
                JsValue::Str(format!(
                    "{}{}",
                    left.to_string_spelling(),
                    right.to_string_spelling()
                ))
            } else {
                JsValue::Num(left.to_number() + right.to_number())
            }
        }
        Binop::Sub => JsValue::Num(left.to_number() - right.to_number()),
        Binop::Mul => JsValue::Num(left.to_number() * right.to_number()),
        Binop::Div => JsValue::Num(left.to_number() / right.to_number()),
        Binop::Rem => JsValue::Num(left.to_number() % right.to_number()),
        Binop::TripleEq => JsValue::Bool(left.strictly_eq(&right)),
        Binop::TripleNe => JsValue::Bool(!left.strictly_eq(&right)),
        Binop::Lt => JsValue::Bool(left.compare(&right)? == std::cmp::Ordering::Less),
        Binop::Le => JsValue::Bool(left.compare(&right)? != std::cmp::Ordering::Greater),
        Binop::Gt => JsValue::Bool(left.compare(&right)? == std::cmp::Ordering::Greater),
        Binop::Ge => JsValue::Bool(left.compare(&right)? != std::cmp::Ordering::Less),
    })
}

/// The Math helpers.
fn math_call(method: &str, args: &[JsValue]) -> Result<JsValue, String> {
    let number = |index: usize| -> Result<f64, String> {
        args.get(index)
            .map(JsValue::to_number)
            .ok_or_else(|| format!("Math.{method}'s argument {} is missing", index + 1))
    };
    Ok(match method {
        "floor" => JsValue::Num(number(0)?.floor()),
        "ceil" => JsValue::Num(number(0)?.ceil()),
        "abs" => JsValue::Num(number(0)?.abs()),
        "min" => {
            let mut smallest = args
                .first()
                .map(JsValue::to_number)
                .unwrap_or(f64::INFINITY);
            for arg in &args[1..] {
                let value = arg.to_number();
                if value < smallest {
                    smallest = value;
                }
            }
            JsValue::Num(smallest)
        }
        "max" => {
            let mut largest = args
                .first()
                .map(JsValue::to_number)
                .unwrap_or(f64::NEG_INFINITY);
            for arg in &args[1..] {
                let value = arg.to_number();
                if value > largest {
                    largest = value;
                }
            }
            JsValue::Num(largest)
        }
        other => {
            return Err(format!(
                "Math.{other:?} is not a helper (floor, ceil, abs, min, max)"
            ))
        }
    })
}

/// The JSON helpers.
fn json_call(method: &str, args: &[JsValue]) -> Result<JsValue, String> {
    match method {
        "stringify" => {
            let Some(value) = args.first() else {
                return Err("JSON.stringify's argument is missing".into());
            };
            serde_json::to_string(&to_json(value))
                .map(JsValue::Str)
                .map_err(|e| format!("JSON.stringify: {e}"))
        }
        "parse" => {
            let Some(JsValue::Str(text)) = args.first() else {
                return Err("JSON.parse needs a string".into());
            };
            let parsed: serde_json::Value =
                serde_json::from_str(text).map_err(|e| format!("JSON.parse: {e}"))?;
            Ok(from_json(&parsed))
        }
        other => Err(format!("JSON.{other:?} is not a helper (stringify, parse)")),
    }
}

/// The syntax shape of one assignment path segment before its index
/// expression has evaluated.
enum PathSeg {
    /// `.name`
    Prop(String),
    /// `[expr]` with the expression to evaluate.
    Index(Expr),
}

/// Collect an lvalue path: the root's name out, the segments in
/// outermost order. `None` for a target that is not name-rooted
/// (the evaluator refuses it, so a script never writes through a
/// temporary it would lose).
fn collect_path(target: &Expr, segments: &mut Vec<PathSeg>) -> Option<String> {
    match target {
        Expr::Ident(name) => Some(name.clone()),
        Expr::Member(base, name) => {
            let root = collect_path(base, segments)?;
            segments.push(PathSeg::Prop(name.clone()));
            Some(root)
        }
        Expr::Index(base, index) => {
            let root = collect_path(base, segments)?;
            segments.push(PathSeg::Index((**index).clone()));
            Some(root)
        }
        _ => None,
    }
}

/// One binding: the dialect's `var`/`let`/`const` are one
/// block-scoped rule, so every binding is a declared value.
#[derive(Debug, Clone)]
enum Binding {
    /// A declared name's value.
    Declared(JsValue),
}

impl Binding {
    /// The binding's value (the builtins are host refs like data).
    fn value(&self) -> Option<&JsValue> {
        match self {
            Binding::Declared(value) => Some(value),
        }
    }
}

/// One scope's binding table.
struct Scope {
    bindings: BTreeMap<String, Binding>,
}

/// The whole scope stack (one `World` per program run; scopes push
/// and pop with the blocks).
struct World {
    scopes: Vec<Scope>,
}

impl World {
    fn push_scope(&mut self) {
        self.scopes.push(Scope {
            bindings: BTreeMap::new(),
        });
    }

    fn pop_scope(&mut self) {
        self.scopes.pop();
    }

    /// The name's latest binding through the scope chain.
    fn lookup(&self, name: &str) -> Option<&Binding> {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.bindings.get(name))
    }

    fn lookup_mut(&mut self, name: &str) -> Option<&mut Binding> {
        self.scopes
            .iter_mut()
            .rev()
            .find_map(|scope| scope.bindings.get_mut(name))
    }

    fn declare(&mut self, name: &str, value: JsValue) {
        // A redeclaration overwrites the innermost binding (the
        // dialect's `var`/`let`/`const` are one block-scoped rule).
        if let Some(scope) = self.scopes.last_mut() {
            scope
                .bindings
                .insert(name.to_string(), Binding::Declared(value));
        }
    }

    /// Write through a path: the root's binding from the scope that
    /// holds it, then the segments. A missing root or a mid-path
    /// miss is the write error a loud dialect reports — a write
    /// through a missing property or array hole is refused (the
    /// read that would follow would only surface `undefined`).
    fn assign(&mut self, root: &str, segs: Vec<Seg>, value: JsValue) -> Result<(), String> {
        let Some(binding) = self.lookup_mut(root) else {
            return Err(format!(
                "the name {root:?} is not declared; declare it with var, let or const \
                 first"
            ));
        };
        let Binding::Declared(slot) = binding;
        let mut target: &mut JsValue = slot;
        // All but the last segment: read-only shape checks.
        for seg in &segs[..segs.len().saturating_sub(1)] {
            match seg {
                Seg::Prop(name) => {
                    if matches!(target.property(name), JsValue::Undefined) {
                        return Err(format!("the path segment {name:?} names no property"));
                    }
                    // Only objects hold named properties; the check
                    // above passed, so the slot exists.
                    target = target
                        .property_slot(name)
                        .expect("the property exists, the slot is in hand");
                }
                Seg::Index(index) => {
                    target = World::index_slot(target, index)?;
                }
            }
        }
        match segs.last() {
            None => {
                *target = value;
                Ok(())
            }
            Some(Seg::Prop(name)) => target.write_property(name, value),
            Some(Seg::Index(index)) => target.write_index(index, value),
        }
    }

    /// The mutable slot one index read names (arrays by number,
    /// objects by string key), without creating anything.
    fn index_slot<'v>(target: &'v mut JsValue, index: &JsValue) -> Result<&'v mut JsValue, String> {
        match target {
            JsValue::Arr(items) => {
                let JsValue::Num(n) = index else {
                    return Err(format!(
                        "an array write needs a numeric index, found {:?}",
                        index.to_string_spelling()
                    ));
                };
                if *n < 0.0 || n.is_nan() || n.fract() != 0.0 || *n >= items.len() as f64 {
                    return Err(format!(
                        "the array index {:?} names no element (a write through a hole is \
                         refused; extend the array with pushes instead)",
                        n
                    ));
                }
                let at = *n as usize;
                items
                    .get_mut(at)
                    .ok_or_else(|| format!("the array index {at:?} names no element"))
            }
            JsValue::Obj(pairs) => {
                let JsValue::Str(key) = index else {
                    return Err(format!(
                        "an object write needs a string key, found {:?}",
                        index.to_string_spelling()
                    ));
                };
                pairs
                    .iter_mut()
                    .rev()
                    .find(|(name, _)| name == key)
                    .map(|(_, slot)| slot)
                    .ok_or_else(|| format!("the key {key:?} names no property"))
            }
            other => Err(format!(
                "the path step [{}] reads an object or an array, found {:?}",
                index.to_string_spelling(),
                other.to_string_spelling()
            )),
        }
    }
}
