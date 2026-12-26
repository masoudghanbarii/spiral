//! What a condition may ask. A question is about recorded evidence, so the
//! same evidence always gives the same way out; no model is asked.
//!
//! ```text
//! changes-requested
//! not ci-green
//! review-draft.verdict == approved and build.files < 40
//! ```

use super::is_name;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Is,
    IsNot,
    AtLeast,
    AtMost,
    Above,
    Below,
}

const OPS: [(&str, Op); 6] = [
    ("==", Op::Is),
    ("!=", Op::IsNot),
    (">=", Op::AtLeast),
    ("<=", Op::AtMost),
    (">", Op::Above),
    ("<", Op::Below),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Clause {
    /// A fact holds, or with `holds: false` it does not.
    Fact { name: String, holds: bool },
    /// What a step recorded, against a value.
    Compare {
        step: String,
        field: String,
        op: Op,
        value: String,
    },
}

/// Every clause must hold.
pub type Question = Vec<Clause>;

pub fn question(text: &str) -> Result<Question, String> {
    text.split(" and ")
        .map(|part| clause(part.trim()))
        .collect()
}

/// `review-draft.verdict`: a step, and what it recorded.
pub fn recorded(text: &str) -> Option<(&str, &str)> {
    text.split_once('.')
        .filter(|(step, field)| is_name(step) && is_name(field))
}

fn clause(text: &str) -> Result<Clause, String> {
    let words: Vec<&str> = text.split_whitespace().collect();
    match words.as_slice() {
        [name] if is_name(name) => Ok(Clause::Fact {
            name: name.to_string(),
            holds: true,
        }),
        ["not", name] if is_name(name) => Ok(Clause::Fact {
            name: name.to_string(),
            holds: false,
        }),
        [subject, op, value] => {
            let (step, field) =
                recorded(subject).ok_or_else(|| format!("`{subject}` must be `step.field`."))?;
            let op = OPS
                .iter()
                .find(|(sign, _)| sign == op)
                .map(|(_, op)| *op)
                .ok_or_else(|| format!("`{op}` is not a comparison. Use == != >= <= > or <."))?;
            let number = value.parse::<f64>().is_ok();
            if !matches!(op, Op::Is | Op::IsNot) && !number {
                return Err(format!("`{value}` must be a number to compare its size."));
            }
            Ok(Clause::Compare {
                step: step.to_string(),
                field: field.to_string(),
                op,
                value: value.to_string(),
            })
        }
        _ => Err(format!(
            "`{text}` is not a question about evidence. Write a fact, or `step.field == value`."
        )),
    }
}
