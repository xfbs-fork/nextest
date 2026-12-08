// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Arithmetic expressions for `test-threads` values, such as
//! `min(4, num-cpus / 2)`.
//!
//! Expressions are parsed with winnow's Pratt parser and evaluated
//! immediately against the number of CPUs. The number of CPUs is fixed for the
//! lifetime of the process, so evaluating eagerly means that errors (such as
//! overflow) are reported when the configuration or command line is parsed,
//! rather than partway through a test run.
//!
//! Results below 1 are clamped to 1, so that the validity of a configuration
//! doesn't depend on the machine it's loaded on.

use crate::errors::TestThreadsParseError;
use std::{fmt, sync::Arc};
use tracing::debug;
use winnow::{
    ModalResult, Parser,
    ascii::{digit1, multispace0},
    combinator::{
        Infix, alt, cut_err, delimited, dispatch, eof, expression, fail, peek, preceded, separated,
        terminated,
    },
    error::{ContextError, ParseError, StrContext, StrContextValue},
    stream::Stream,
    token::any,
};

/// A `test-threads` value written as an arithmetic expression, for example
/// `min(4, num-cpus / 2)`.
///
/// The expression is evaluated against the number of CPUs when it is parsed.
/// Its [`Display`](fmt::Display) implementation shows the expression rather
/// than the evaluated value.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TestThreadsExpr {
    expr: Arc<Expr>,
    /// The evaluated value, before clamping to 1.
    unclamped: i64,
    num_cpus: usize,
}

impl TestThreadsExpr {
    /// Returns the number of threads this expression evaluated to, clamped to
    /// at least 1.
    pub fn value(&self) -> usize {
        // Results below 1 typically mean that the machine is smaller than the
        // expression assumed (e.g. `num-cpus / 2` with one CPU). Running
        // tests serially is the sensible fallback, and it matches the
        // behavior of bare negative integers.
        //
        // Log here rather than at parse time: parsing can happen before
        // logging is initialized (for command-line arguments), and
        // configuration may be parsed several times or contain profiles that
        // aren't used.
        if self.unclamped < 1 {
            debug!(
                "test-threads expression `{}` evaluates to {} with num-cpus = {}, \
                 clamping to 1",
                self.expr, self.unclamped, self.num_cpus,
            );
            1
        } else {
            usize::try_from(self.unclamped).expect("checked at parse time")
        }
    }
}

impl fmt::Display for TestThreadsExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.expr.fmt(f)
    }
}

/// The result of parsing a `test-threads` string.
#[derive(Debug, Eq, PartialEq)]
pub(super) enum ParsedTestThreads {
    /// The input was a single integer, possibly negative or parenthesized.
    Integer(i64),

    /// The input was `num-cpus` on its own.
    NumCpus,

    /// The input was a compound expression.
    Expr(TestThreadsExpr),
}

/// Parses and evaluates a `test-threads` string.
///
/// A bare negative integer (e.g. `-2`) is accepted for backwards
/// compatibility and returned as [`ParsedTestThreads::Integer`]. Within an
/// expression, negative literals are rejected, because `max(1, -2)` almost
/// certainly isn't what the user meant.
pub(super) fn parse_test_threads(
    input: &str,
    num_cpus: usize,
) -> Result<ParsedTestThreads, TestThreadsParseError> {
    if let Ok(n) = input.trim().parse::<i64>() {
        return Ok(ParsedTestThreads::Integer(n));
    }

    let expr = top_level
        .parse(input)
        .map_err(|err| syntax_error(input, &err))?;

    match expr {
        Expr::Int(n) => Ok(ParsedTestThreads::Integer(n)),
        Expr::NumCpus => Ok(ParsedTestThreads::NumCpus),
        expr => {
            // Use i64 for evaluation so that intermediate results such as
            // `num-cpus - 16` can be negative.
            let num_cpus_i64 = i64::try_from(num_cpus).map_err(|_| overflow(&expr))?;
            let value = expr.eval(num_cpus_i64)?;
            // Check here that a positive value fits in a usize, so that
            // TestThreadsExpr::value can't fail.
            if value > 0 && usize::try_from(value).is_err() {
                return Err(overflow(&expr));
            }
            Ok(ParsedTestThreads::Expr(TestThreadsExpr {
                expr: Arc::new(expr),
                unclamped: value,
                num_cpus,
            }))
        }
    }
}

fn overflow(expr: &Expr) -> TestThreadsParseError {
    TestThreadsParseError::Overflow {
        expr: expr.to_string(),
    }
}

fn syntax_error(input: &str, err: &ParseError<&str, ContextError>) -> TestThreadsParseError {
    let column = input[..err.offset()].chars().count() + 1;
    let inner = err.inner();

    let label = inner.context().find_map(|c| match c {
        StrContext::Label(label) => Some(*label),
        _ => None,
    });
    let expected: Vec<_> = inner
        .context()
        .filter_map(|c| match c {
            StrContext::Expected(StrContextValue::Description(desc)) => Some(*desc),
            _ => None,
        })
        .collect();

    let message = if let Some(label) = label {
        label.to_owned()
    } else if let Some(expected) = expected.first() {
        format!("expected {expected}")
    } else {
        "unexpected input".to_owned()
    };

    TestThreadsParseError::Syntax { column, message }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Expr {
    Int(i64),
    NumCpus,
    BinOp(BinOp, Box<Expr>, Box<Expr>),
    Min(Vec<Expr>),
    Max(Vec<Expr>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
}

impl BinOp {
    fn as_str(self) -> &'static str {
        match self {
            Self::Add => "+",
            Self::Sub => "-",
            Self::Mul => "*",
            Self::Div => "/",
        }
    }

    fn precedence(self) -> u8 {
        match self {
            Self::Add | Self::Sub => 1,
            Self::Mul | Self::Div => 2,
        }
    }
}

impl Expr {
    fn bin_op(op: BinOp, lhs: Self, rhs: Self) -> Self {
        Self::BinOp(op, Box::new(lhs), Box::new(rhs))
    }

    fn precedence(&self) -> u8 {
        match self {
            Self::BinOp(op, _, _) => op.precedence(),
            Self::Int(_) | Self::NumCpus | Self::Min(_) | Self::Max(_) => u8::MAX,
        }
    }

    fn eval(&self, num_cpus: i64) -> Result<i64, TestThreadsParseError> {
        let value = match self {
            Self::Int(n) => Some(*n),
            Self::NumCpus => Some(num_cpus),
            Self::BinOp(op, lhs, rhs) => {
                // Only positive integer literals are allowed as divisors, so
                // that division by zero is impossible regardless of the
                // number of CPUs.
                if *op == BinOp::Div && !matches!(**rhs, Self::Int(d) if d > 0) {
                    return Err(TestThreadsParseError::InvalidDivisor {
                        divisor: rhs.to_string(),
                    });
                }
                let lhs = lhs.eval(num_cpus)?;
                let rhs = rhs.eval(num_cpus)?;
                match op {
                    BinOp::Add => lhs.checked_add(rhs),
                    BinOp::Sub => lhs.checked_sub(rhs),
                    BinOp::Mul => lhs.checked_mul(rhs),
                    // Floor division, so that e.g. `(num-cpus - 9) / 2` rounds
                    // towards negative infinity rather than towards zero.
                    BinOp::Div => lhs.checked_div_euclid(rhs),
                }
            }
            // The parser guarantees that min and max have at least two
            // arguments, so the initial values are never returned.
            Self::Min(args) => Some(
                args.iter()
                    .try_fold(i64::MAX, |acc, arg| Ok(acc.min(arg.eval(num_cpus)?)))?,
            ),
            Self::Max(args) => Some(
                args.iter()
                    .try_fold(i64::MIN, |acc, arg| Ok(acc.max(arg.eval(num_cpus)?)))?,
            ),
        };
        value.ok_or_else(|| overflow(self))
    }

    fn fmt_operand(&self, f: &mut fmt::Formatter<'_>, parens: bool) -> fmt::Result {
        if parens {
            write!(f, "({self})")
        } else {
            write!(f, "{self}")
        }
    }
}

impl fmt::Display for Expr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Int(n) => write!(f, "{n}"),
            Self::NumCpus => write!(f, "num-cpus"),
            Self::BinOp(op, lhs, rhs) => {
                // All operators are left-associative, so the right operand
                // needs parentheses at equal precedence: `a - (b - c)`.
                lhs.fmt_operand(f, lhs.precedence() < op.precedence())?;
                write!(f, " {} ", op.as_str())?;
                rhs.fmt_operand(f, rhs.precedence() <= op.precedence())
            }
            Self::Min(args) => fmt_call(f, "min", args),
            Self::Max(args) => fmt_call(f, "max", args),
        }
    }
}

fn fmt_call(f: &mut fmt::Formatter<'_>, name: &str, args: &[Expr]) -> fmt::Result {
    write!(f, "{name}(")?;
    for (i, arg) in args.iter().enumerate() {
        if i > 0 {
            write!(f, ", ")?;
        }
        write!(f, "{arg}")?;
    }
    write!(f, ")")
}

// ---
// Parser
// ---

const NEGATIVE_LITERAL_MESSAGE: &str = "negative numbers are not allowed in expressions \
     (hint: to subtract from the number of CPUs, write `num-cpus - N`)";

fn top_level(input: &mut &str) -> ModalResult<Expr> {
    terminated(
        expr,
        (
            multispace0,
            eof.context(StrContext::Expected(StrContextValue::Description(
                "an operator or the end of the input",
            ))),
        ),
    )
    .parse_next(input)
}

fn expr(input: &mut &str) -> ModalResult<Expr> {
    expression(operand)
        .infix(preceded(
            multispace0,
            dispatch! {any;
                '+' => Infix::Left(5, |_, a, b| Ok(Expr::bin_op(BinOp::Add, a, b))),
                '-' => Infix::Left(5, |_, a, b| Ok(Expr::bin_op(BinOp::Sub, a, b))),
                '*' => Infix::Left(7, |_, a, b| Ok(Expr::bin_op(BinOp::Mul, a, b))),
                '/' => Infix::Left(7, |_, a, b| Ok(Expr::bin_op(BinOp::Div, a, b))),
                _ => fail,
            },
        ))
        .parse_next(input)
}

fn operand(input: &mut &str) -> ModalResult<Expr> {
    preceded(
        multispace0,
        alt((
            negative_literal,
            integer,
            "num-cpus".value(Expr::NumCpus),
            call,
            delimited(
                '(',
                expr,
                cut_err((multispace0, ')')).context(StrContext::Expected(
                    StrContextValue::Description("an operator or `)`"),
                )),
            ),
            // An operand is always required where this parser is called, so
            // failing to find one is a hard error. (This must be a cut: winnow's
            // Pratt parser wraps the operand parser in `opt`, which would
            // otherwise discard this context.)
            cut_err(fail).context(StrContext::Expected(StrContextValue::Description(
                "an integer, `num-cpus`, `min(...)`, `max(...)`, or `(`",
            ))),
        )),
    )
    .parse_next(input)
}

fn negative_literal(input: &mut &str) -> ModalResult<Expr> {
    // Peek rather than consume, so that the error points at the `-`.
    peek('-').parse_next(input)?;
    cut_err(fail)
        .context(StrContext::Label(NEGATIVE_LITERAL_MESSAGE))
        .parse_next(input)
}

fn integer(input: &mut &str) -> ModalResult<Expr> {
    let start = input.checkpoint();
    let digits = digit1.parse_next(input)?;
    match digits.parse::<i64>() {
        Ok(n) => Ok(Expr::Int(n)),
        Err(_) => {
            input.reset(&start);
            cut_err(fail)
                .context(StrContext::Label("integer is too large"))
                .parse_next(input)
        }
    }
}

fn call(input: &mut &str) -> ModalResult<Expr> {
    let start = input.checkpoint();
    let name = alt(("min", "max")).parse_next(input)?;
    cut_err((multispace0, '('))
        .context(StrContext::Expected(StrContextValue::Description("`(`")))
        .parse_next(input)?;
    let args: Vec<Expr> = cut_err(separated(1.., expr, (multispace0, ','))).parse_next(input)?;
    cut_err((multispace0, ')'))
        .context(StrContext::Expected(StrContextValue::Description(
            "an operator, `,`, or `)`",
        )))
        .parse_next(input)?;

    if args.len() < 2 {
        input.reset(&start);
        return cut_err(fail)
            .context(StrContext::Label(
                "min and max require at least two arguments",
            ))
            .parse_next(input);
    }

    Ok(match name {
        "min" => Expr::Min(args),
        "max" => Expr::Max(args),
        _ => unreachable!("only min and max are parsed"),
    })
}
