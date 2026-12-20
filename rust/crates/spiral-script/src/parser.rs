//! spiral_script::parser — the script's syntax tree (issue #201).
//!
//! A recursive-descent parser for the dialect's grammar: variable
//! statements, assignments, the classic `for` loop, `while`, `if`/
//! `else`, `return` (top level or nothing), `break`/`continue`,
//! blocks, and the expression grammar with the JavaScript precedence
//! ladder and `spiral.*` member calls. Everything the dialect does
//! not speak is a loud parse error at the offending token — never a
//! silent reinterpretation.

use crate::lexer::{Punct, Token};

/// One statement.
#[derive(Debug, Clone, PartialEq)]
pub enum Stmt {
    /// `var`/`let`/`const` with its initializer.
    Var {
        /// The declaration's name.
        name: String,
        /// The initializer (`var x;` stands — JavaScript's hoisted
        /// `undefined`).
        init: Option<Expr>,
    },
    /// An expression statement (assignment, a call, a bare literal).
    Expr(Expr),
    /// `if (cond) { … } else { … }` (the `else if` chain is sugar
    /// the parser unfolds: else holding one `If`).
    If {
        /// The condition.
        cond: Expr,
        /// The then-body.
        then_body: Vec<Stmt>,
        /// The else-body, when the statement carries one.
        else_body: Option<Vec<Stmt>>,
    },
    /// `while (cond) { … }`.
    While {
        /// The condition.
        cond: Expr,
        /// The body.
        body: Vec<Stmt>,
    },
    /// The classic `for (init; cond; update) { … }` (each clause
    /// optional; an object-iterator `for…in` is not this dialect).
    For {
        /// The init clause (a `var` or an expression).
        init: Option<Box<Stmt>>,
        /// The condition clause (`None` is JavaScript's `true`).
        cond: Option<Expr>,
        /// The update clause.
        update: Option<Expr>,
        /// The body.
        body: Vec<Stmt>,
    },
    /// `return expr?` (top level: the script's result, or inside
    /// nothing else — the dialect has no user functions yet).
    Return(Option<Expr>),
    /// `break;` (a loop's exit).
    Break,
    /// `continue;` (the next iteration).
    Continue,
    /// `{ … }` a bare block.
    Block(Vec<Stmt>),
}

/// One expression.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    /// A numeric literal.
    Num(f64),
    /// A string literal.
    Str(String),
    /// A boolean.
    Bool(bool),
    /// `null`.
    Null,
    /// `undefined`.
    Undefined,
    /// An array literal.
    Array(Vec<Expr>),
    /// An object literal (string or identifier keys).
    Object(Vec<(String, Expr)>),
    /// An identifier read.
    Ident(String),
    /// `a.b`
    Member(Box<Expr>, String),
    /// `a[b]`
    Index(Box<Expr>, Box<Expr>),
    /// `callee(args)`; the callee is a full postfix expression
    /// (`spiral.queue_len()`, `Math.floor(x)`, `Number(s)`).
    Call(Box<Expr>, Vec<Expr>),
    /// `!x`, `-x`, `+x`.
    Unary(Unop, Box<Expr>),
    /// `a op b` for the arithmetic and comparison operators.
    Binary(Binop, Box<Expr>, Box<Expr>),
    /// `a && b`, `a || b` (short-circuit evaluation).
    Logical(Logic, Box<Expr>, Box<Expr>),
    /// `cond ? then : else`.
    Ternary(Box<Expr>, Box<Expr>, Box<Expr>),
    /// `target = value` (the target is an identifier, member or
    /// index; anything else is a parse error).
    Assign(Box<Expr>, Box<Expr>),
}

/// The unary operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unop {
    /// `!`
    Not,
    /// `-`
    Negate,
    /// `+`
    Plus,
}

/// The binary arithmetic and comparison operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Binop {
    /// `+` (numbers add, strings concatenate, `+` between a string
    /// and anything else concatenates — JavaScript's rule).
    Add,
    /// `-`
    Sub,
    /// `*`
    Mul,
    /// `/`
    Div,
    /// `%`
    Rem,
    /// `===` (with `==` folded onto it).
    TripleEq,
    /// `!==` (with `!=` folded onto it).
    TripleNe,
    /// `<`
    Lt,
    /// `<=`
    Le,
    /// `>`
    Gt,
    /// `>=`
    Ge,
}

/// The short-circuit operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Logic {
    /// `&&`
    And,
    /// `||`
    Or,
}

/// A parse error: the offending token's index and the reason.
#[derive(Debug, Clone, PartialEq)]
pub struct ParseError {
    /// The token index the problem sat at.
    pub at: usize,
    /// The reason.
    pub reason: String,
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "token {}: {}", self.at, self.reason)
    }
}

/// The recursion ceiling: a nesting this deep is not a script but a
/// stack-exhaustion attack, and the parser refuses it before the
/// interpreter can ever load it.
const MAX_DEPTH: usize = 48;

/// Parse the whole program or report the token that broke it.
pub fn parse(tokens: &[Token]) -> Result<Vec<Stmt>, ParseError> {
    let mut parser = Parser {
        tokens,
        at: 0,
        depth: 0,
    };
    let mut program = Vec::new();
    while !parser.at_eof() {
        let statement = parser.statement()?;
        program.push(statement);
    }
    Ok(program)
}

struct Parser<'t> {
    tokens: &'t [Token],
    at: usize,
    depth: usize,
}

impl Parser<'_> {
    fn at_eof(&self) -> bool {
        matches!(self.peek(), Token::Eof)
    }

    fn peek(&self) -> &Token {
        self.tokens.get(self.at).unwrap_or(&Token::Eof)
    }

    fn bump(&mut self) -> Token {
        let token = self.peek().clone();
        if self.at < self.tokens.len() {
            self.at += 1;
        }
        token
    }

    fn error(&self, reason: impl Into<String>) -> ParseError {
        ParseError {
            at: self.at,
            reason: reason.into(),
        }
    }

    fn expect_punct(&mut self, punct: Punct, what: &str) -> Result<(), ParseError> {
        match self.peek() {
            Token::Punct(p) if *p == punct => {
                self.bump();
                Ok(())
            }
            other => Err(ParseError {
                at: self.at,
                reason: format!(
                    "a {what} needs {:?} next, found {other:?}",
                    punct_text(punct)
                ),
            }),
        }
    }

    fn at_punct(&self, punct: Punct) -> bool {
        matches!(self.peek(), Token::Punct(p) if *p == punct)
    }

    fn eat_punct(&mut self, punct: Punct) -> bool {
        if self.at_punct(punct) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn enter(&mut self) -> Result<(), ParseError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(self.error("the nesting is too deep for a script"));
        }
        Ok(())
    }

    fn leave(&mut self) {
        self.depth -= 1;
    }

    /// One statement.
    fn statement(&mut self) -> Result<Stmt, ParseError> {
        self.enter()?;
        let result = self.statement_inner();
        self.leave();
        result
    }

    fn statement_inner(&mut self) -> Result<Stmt, ParseError> {
        match self.peek().clone() {
            Token::Eof => Err(self.error("a statement was expected but the script ended")),
            Token::Punct(Punct::OpenBrace) => {
                self.bump();
                let body = self.block_body()?;
                Ok(Stmt::Block(body))
            }
            Token::Punct(Punct::Semi) => {
                // An empty statement: nothing.
                self.bump();
                Ok(Stmt::Block(Vec::new()))
            }
            Token::Ident(word) => match word.as_str() {
                "var" | "let" | "const" => {
                    let declaration = self.var_statement()?;
                    Ok(declaration)
                }
                "if" => self.if_statement(),
                "while" => self.while_statement(),
                "for" => self.for_statement(),
                "return" => {
                    self.bump();
                    let expr = if self.at_punct(Punct::Semi) || self.at_eof() {
                        None
                    } else {
                        Some(self.expression()?)
                    };
                    self.expect_punct(Punct::Semi, "return statement")?;
                    Ok(Stmt::Return(expr))
                }
                "break" => {
                    self.bump();
                    self.expect_punct(Punct::Semi, "break statement")?;
                    Ok(Stmt::Break)
                }
                "continue" => {
                    self.bump();
                    self.expect_punct(Punct::Semi, "continue statement")?;
                    Ok(Stmt::Continue)
                }
                // A function declaration is not this dialect (loud,
                // so a script never reads as if it had).
                "function" => Err(self.error(
                    "function declarations are not part of the script dialect; write \
                     top-level statements and loops",
                )),
                // A class, an import, a delete, a debugger — none of
                // these are statements this dialect accepts, and
                // treating one as an identifier read would misread
                // the script.
                word if is_reserved(word) => Err(self.error(format!(
                    "the keyword {word:?} is reserved and not part of the script dialect"
                ))),
                _ => self.expression_statement(),
            },
            _ => self.expression_statement(),
        }
    }

    fn var_statement(&mut self) -> Result<Stmt, ParseError> {
        self.bump(); // the keyword
        let Token::Ident(name) = self.peek().clone() else {
            return Err(self.error("a declaration needs a name"));
        };
        if is_reserved(&name) {
            return Err(self.error(format!(
                "a declaration's name cannot be the reserved word {name:?}"
            )));
        }
        self.bump();
        let init = if self.eat_punct(Punct::Assign) {
            // `var x = …` — but never `var x = y = …`: the dialect's
            // assignment moves through the expression grammar, so a
            // chained assignment parses and evaluates like
            // JavaScript's.
            Some(self.assignment()?)
        } else {
            None
        };
        self.expect_punct(Punct::Semi, "declaration")?;
        Ok(Stmt::Var { name, init })
    }

    fn if_statement(&mut self) -> Result<Stmt, ParseError> {
        self.bump(); // `if`
        self.expect_punct(Punct::OpenParen, "if statement")?;
        let cond = self.expression()?;
        self.expect_punct(Punct::CloseParen, "if condition")?;
        let then_body = self.block_or_statement()?;
        let else_body = if self.peek_ident_is("else") {
            self.bump();
            if self.peek_ident_is("if") {
                // `else if`: unfold into the else-body's single If.
                let chained = self.if_statement()?;
                Some(vec![chained])
            } else {
                Some(self.block_or_statement()?)
            }
        } else {
            None
        };
        Ok(Stmt::If {
            cond,
            then_body,
            else_body,
        })
    }

    fn while_statement(&mut self) -> Result<Stmt, ParseError> {
        self.bump(); // `while`
        self.expect_punct(Punct::OpenParen, "while loop")?;
        let cond = self.expression()?;
        self.expect_punct(Punct::CloseParen, "while condition")?;
        let body = self.block_or_statement()?;
        Ok(Stmt::While { cond, body })
    }

    fn for_statement(&mut self) -> Result<Stmt, ParseError> {
        self.bump(); // `for`
        self.expect_punct(Punct::OpenParen, "for loop")?;
        // The init clause: `var x = 0` or an expression or nothing. A
        // declaration statement eats its own `;`, which in the loop
        // head IS the clause separator — the caller skips a second
        // one exactly then.
        let init_consumed_separator = matches!(
            self.peek(),
            Token::Ident(word)
                if matches!(word.as_str(), "var" | "let" | "const")
        );
        let init = match self.peek() {
            Token::Punct(Punct::Semi) => None,
            Token::Ident(word) if matches!(word.as_str(), "var" | "let" | "const") => {
                let statement = self.var_statement()?;
                Some(Box::new(statement))
            }
            _ => Some(Box::new(Stmt::Expr(self.expression()?))),
        };
        if !init_consumed_separator {
            self.expect_punct(Punct::Semi, "for loop's init clause")?;
        }
        let cond = if self.at_punct(Punct::Semi) {
            None
        } else {
            Some(self.expression()?)
        };
        self.expect_punct(Punct::Semi, "for loop's condition clause")?;
        let update = if self.at_punct(Punct::CloseParen) {
            None
        } else {
            Some(self.expression()?)
        };
        self.expect_punct(Punct::CloseParen, "for loop's clauses")?;
        let body = self.block_or_statement()?;
        Ok(Stmt::For {
            init,
            cond,
            update,
            body,
        })
    }

    fn peek_ident_is(&self, word: &str) -> bool {
        matches!(self.peek(), Token::Ident(text) if text == word)
    }

    fn block_or_statement(&mut self) -> Result<Vec<Stmt>, ParseError> {
        // The dialect's control flow takes braced blocks or one bare
        // statement, JavaScript's rule.
        if self.at_punct(Punct::OpenBrace) {
            self.bump();
            self.block_body()
        } else {
            Ok(vec![self.statement()?])
        }
    }

    fn block_body(&mut self) -> Result<Vec<Stmt>, ParseError> {
        let mut body = Vec::new();
        while !self.at_punct(Punct::CloseBrace) {
            if self.at_eof() {
                return Err(self.error("a block needs its closing brace"));
            }
            body.push(self.statement()?);
        }
        self.bump(); // the closing brace
        Ok(body)
    }

    fn expression_statement(&mut self) -> Result<Stmt, ParseError> {
        let expr = self.expression()?;
        self.expect_punct(Punct::Semi, "statement")?;
        Ok(Stmt::Expr(expr))
    }

    /// The whole expression grammar's top: assignment (right
    /// associative, targets checked).
    fn expression(&mut self) -> Result<Expr, ParseError> {
        self.assignment()
    }

    fn assignment(&mut self) -> Result<Expr, ParseError> {
        self.enter()?;
        let left = self.ternary()?;
        let result = if self.at_punct(Punct::Assign) {
            self.bump();
            match &left {
                Expr::Ident(_) | Expr::Member(_, _) | Expr::Index(_, _) => {
                    let value = self.assignment()?;
                    Ok(Expr::Assign(Box::new(left), Box::new(value)))
                }
                _ => Err(self.error("an assignment needs a name, member or index target")),
            }
        } else {
            Ok(left)
        };
        self.leave();
        result
    }

    fn ternary(&mut self) -> Result<Expr, ParseError> {
        let cond = self.logical_or()?;
        if self.at_punct(Punct::Question) {
            self.bump();
            let then_expr = self.assignment()?;
            self.expect_punct(Punct::Colon, "ternary")?;
            let else_expr = self.assignment()?;
            return Ok(Expr::Ternary(
                Box::new(cond),
                Box::new(then_expr),
                Box::new(else_expr),
            ));
        }
        Ok(cond)
    }

    fn logical_or(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.logical_and()?;
        while self.at_punct(Punct::OrOr) {
            self.bump();
            let right = self.logical_and()?;
            left = Expr::Logical(Logic::Or, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn logical_and(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.equality()?;
        while self.at_punct(Punct::AndAnd) {
            self.bump();
            let right = self.equality()?;
            left = Expr::Logical(Logic::And, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn equality(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.relational()?;
        loop {
            let binop = match self.peek() {
                Token::Punct(Punct::TripleEq) => Binop::TripleEq,
                Token::Punct(Punct::TripleNe) => Binop::TripleNe,
                _ => break,
            };
            self.bump();
            let right = self.relational()?;
            left = Expr::Binary(binop, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn relational(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.additive()?;
        loop {
            let binop = match self.peek() {
                Token::Punct(Punct::Lt) => Binop::Lt,
                Token::Punct(Punct::Le) => Binop::Le,
                Token::Punct(Punct::Gt) => Binop::Gt,
                Token::Punct(Punct::Ge) => Binop::Ge,
                _ => break,
            };
            self.bump();
            let right = self.additive()?;
            left = Expr::Binary(binop, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn additive(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.multiplicative()?;
        loop {
            let binop = match self.peek() {
                Token::Punct(Punct::Plus) => Binop::Add,
                Token::Punct(Punct::Minus) => Binop::Sub,
                _ => break,
            };
            self.bump();
            let right = self.multiplicative()?;
            left = Expr::Binary(binop, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn multiplicative(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.unary()?;
        loop {
            let binop = match self.peek() {
                Token::Punct(Punct::Star) => Binop::Mul,
                Token::Punct(Punct::Slash) => Binop::Div,
                Token::Punct(Punct::Percent) => Binop::Rem,
                _ => break,
            };
            self.bump();
            let right = self.unary()?;
            left = Expr::Binary(binop, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn unary(&mut self) -> Result<Expr, ParseError> {
        self.enter()?;
        let result = self.unary_inner();
        self.leave();
        result
    }

    fn unary_inner(&mut self) -> Result<Expr, ParseError> {
        let unop = match self.peek() {
            Token::Punct(Punct::Bang) => Some(Unop::Not),
            Token::Punct(Punct::Minus) => Some(Unop::Negate),
            Token::Punct(Punct::Plus) => Some(Unop::Plus),
            _ => None,
        };
        if let Some(unop) = unop {
            self.bump();
            let operand = self.unary()?;
            return Ok(Expr::Unary(unop, Box::new(operand)));
        }
        self.postfix()
    }

    /// The postfix ladder: a primary with member, index and call
    /// suffixes.
    fn postfix(&mut self) -> Result<Expr, ParseError> {
        self.enter()?;
        let result = self.postfix_inner();
        self.leave();
        result
    }

    fn postfix_inner(&mut self) -> Result<Expr, ParseError> {
        let mut expr = self.primary()?;
        loop {
            if self.at_punct(Punct::Dot) {
                self.bump();
                let Token::Ident(name) = self.peek().clone() else {
                    return Err(self.error("a member access needs a property name"));
                };
                if is_reserved(&name) {
                    return Err(self.error(format!(
                        "a property name cannot be the reserved word {name:?}"
                    )));
                }
                self.bump();
                expr = Expr::Member(Box::new(expr), name);
                continue;
            }
            if self.at_punct(Punct::OpenBracket) {
                self.bump();
                let index = self.expression()?;
                self.expect_punct(Punct::CloseBracket, "index access")?;
                expr = Expr::Index(Box::new(expr), Box::new(index));
                continue;
            }
            if self.at_punct(Punct::OpenParen) {
                if !matches!(expr, Expr::Ident(_) | Expr::Member(_, _)) {
                    return Err(self.error(
                        "a call needs a name or a dotted name as its callee (no method \
                         extraction in the dialect)",
                    ));
                }
                self.bump();
                let args = self.argument_list()?;
                expr = Expr::Call(Box::new(expr), args);
                continue;
            }
            break;
        }
        Ok(expr)
    }

    fn argument_list(&mut self) -> Result<Vec<Expr>, ParseError> {
        let mut args = Vec::new();
        if self.at_punct(Punct::CloseParen) {
            self.bump();
            return Ok(args);
        }
        loop {
            args.push(self.expression()?);
            if self.eat_punct(Punct::Comma) {
                continue;
            }
            self.expect_punct(Punct::CloseParen, "the argument list")?;
            return Ok(args);
        }
    }

    fn primary(&mut self) -> Result<Expr, ParseError> {
        match self.peek().clone() {
            Token::Num(n) => {
                self.bump();
                Ok(Expr::Num(n))
            }
            Token::Str(text) => {
                self.bump();
                Ok(Expr::Str(text))
            }
            Token::Ident(word) => match word.as_str() {
                "true" => {
                    self.bump();
                    Ok(Expr::Bool(true))
                }
                "false" => {
                    self.bump();
                    Ok(Expr::Bool(false))
                }
                "null" => {
                    self.bump();
                    Ok(Expr::Null)
                }
                "undefined" => {
                    self.bump();
                    Ok(Expr::Undefined)
                }
                word if is_reserved(word) => Err(self.error(format!(
                    "the keyword {word:?} is reserved and not part of the script dialect"
                ))),
                _ => {
                    self.bump();
                    Ok(Expr::Ident(word))
                }
            },
            Token::Punct(Punct::OpenParen) => {
                self.bump();
                let expr = self.expression()?;
                self.expect_punct(Punct::CloseParen, "parenthesized expression")?;
                Ok(expr)
            }
            Token::Punct(Punct::OpenBracket) => {
                self.bump();
                let mut items = Vec::new();
                if self.at_punct(Punct::CloseBracket) {
                    self.bump();
                    return Ok(Expr::Array(items));
                }
                loop {
                    items.push(self.expression()?);
                    if self.eat_punct(Punct::Comma) {
                        continue;
                    }
                    self.expect_punct(Punct::CloseBracket, "array literal")?;
                    return Ok(Expr::Array(items));
                }
            }
            Token::Punct(Punct::OpenBrace) => {
                self.bump();
                let object = self.object_body()?;
                Ok(Expr::Object(object))
            }
            other => Err(self.error(format!(
                "a value, name or parenthesized expression was expected, found {other:?}"
            ))),
        }
    }

    /// The object literal's body, the `{` already bumped.
    fn object_body(&mut self) -> Result<Vec<(String, Expr)>, ParseError> {
        let mut pairs = Vec::new();
        if self.at_punct(Punct::CloseBrace) {
            self.bump();
            return Ok(pairs);
        }
        loop {
            let key = match self.peek().clone() {
                Token::Ident(word) if !is_reserved(&word) => {
                    self.bump();
                    word
                }
                Token::Str(text) => {
                    self.bump();
                    text
                }
                other => {
                    return Err(self.error(format!(
                        "an object literal's key needs a name or a quoted string, found \
                         {other:?}"
                    )));
                }
            };
            self.expect_punct(Punct::Colon, "object literal")?;
            let value = self.assignment()?;
            pairs.push((key, value));
            if self.eat_punct(Punct::Comma) {
                continue;
            }
            self.expect_punct(Punct::CloseBrace, "object literal")?;
            return Ok(pairs);
        }
    }
}

/// The reserved words the parser names in errors: the control
/// keywords the dialect speaks plus the ones JavaScript holds that
/// this dialect deliberately does not.
pub fn is_reserved(word: &str) -> bool {
    matches!(
        word,
        "break"
            | "case"
            | "catch"
            | "class"
            | "const"
            | "continue"
            | "debugger"
            | "default"
            | "delete"
            | "do"
            | "else"
            | "enum"
            | "export"
            | "extends"
            | "false"
            | "finally"
            | "for"
            | "function"
            | "if"
            | "import"
            | "in"
            | "instanceof"
            | "new"
            | "null"
            | "return"
            | "super"
            | "switch"
            | "this"
            | "throw"
            | "true"
            | "try"
            | "typeof"
            | "var"
            | "void"
            | "while"
            | "with"
            | "yield"
            | "let"
            | "static"
            | "await"
            | "undefined"
    )
}

/// The textual spelling of one punctuation (the error messages').
fn punct_text(punct: Punct) -> &'static str {
    match punct {
        Punct::Semi => "';'",
        Punct::Comma => "','",
        Punct::OpenParen => "'('",
        Punct::CloseParen => "')'",
        Punct::OpenBrace => "'{'",
        Punct::CloseBrace => "'}'",
        Punct::OpenBracket => "'['",
        Punct::CloseBracket => "']'",
        Punct::Colon => "':'",
        Punct::Question => "'?'",
        Punct::Dot => "'.'",
        Punct::Assign => "'='",
        Punct::TripleEq => "'==='",
        Punct::TripleNe => "'!=='",
        Punct::Lt => "'<'",
        Punct::Le => "'<='",
        Punct::Gt => "'>'",
        Punct::Ge => "'>='",
        Punct::Plus => "'+'",
        Punct::Minus => "'-'",
        Punct::Star => "'*'",
        Punct::Slash => "'/'",
        Punct::Percent => "'%'",
        Punct::AndAnd => "'&&'",
        Punct::OrOr => "'||'",
        Punct::Bang => "'!'",
    }
}
