// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::test_threads_expr::{ParsedTestThreads, TestThreadsExpr, parse_test_threads};
use crate::{config::core::get_num_cpus, errors::TestThreadsParseError};
use serde::Deserialize;
use std::{fmt, str::FromStr};

/// Number of threads to run tests with.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TestThreads {
    /// Run tests with a fixed number of threads.
    Count(usize),

    /// Run tests with one thread per logical CPU.
    NumCpus,

    /// Run tests with a number of threads computed from an expression, such
    /// as `2 * num-cpus`.
    Expr(TestThreadsExpr),
}

impl TestThreads {
    /// Gets the actual number of test threads computed at runtime.
    pub fn compute(&self) -> usize {
        match self {
            Self::Count(threads) => *threads,
            Self::NumCpus => get_num_cpus(),
            Self::Expr(expr) => expr.value(),
        }
    }

    fn parse_with_num_cpus(input: &str, num_cpus: usize) -> Result<Self, TestThreadsParseError> {
        match parse_test_threads(input, num_cpus)? {
            ParsedTestThreads::Integer(n) => Self::from_integer(n, num_cpus),
            ParsedTestThreads::NumCpus => Ok(Self::NumCpus),
            ParsedTestThreads::Expr(expr) => Ok(Self::Expr(expr)),
        }
    }

    /// Converts a bare integer into a thread count.
    ///
    /// For backwards compatibility, a negative integer means "the number of
    /// CPUs minus N", clamped to 1.
    fn from_integer(n: i64, num_cpus: usize) -> Result<Self, TestThreadsParseError> {
        if n == 0 {
            return Err(TestThreadsParseError::Zero);
        }
        let overflow = || TestThreadsParseError::Overflow {
            expr: n.to_string(),
        };
        if n > 0 {
            return usize::try_from(n).map(Self::Count).map_err(|_| overflow());
        }
        let num_cpus = i64::try_from(num_cpus).map_err(|_| overflow())?;
        // num_cpus is non-negative and n is negative, so this can't overflow.
        let threads = (num_cpus + n).max(1);
        Ok(Self::Count(
            usize::try_from(threads).expect("threads is positive"),
        ))
    }
}

impl FromStr for TestThreads {
    type Err = TestThreadsParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_with_num_cpus(s, get_num_cpus())
    }
}

impl fmt::Display for TestThreads {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Count(threads) => write!(f, "{threads}"),
            Self::NumCpus => write!(f, "num-cpus"),
            Self::Expr(expr) => write!(f, "{expr}"),
        }
    }
}

impl<'de> Deserialize<'de> for TestThreads {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct V;

        impl serde::de::Visitor<'_> for V {
            type Value = TestThreads;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                write!(
                    formatter,
                    "an integer, the string \"num-cpus\", or an expression \
                     such as \"2 * num-cpus\""
                )
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                v.parse().map_err(E::custom)
            }

            // Note that TOML uses i64, not u64.
            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                TestThreads::from_integer(v, get_num_cpus()).map_err(E::custom)
            }
        }

        deserializer.deserialize_any(V)
    }
}

#[cfg(feature = "config-schema")]
impl schemars::JsonSchema for TestThreads {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "TestThreads".into()
    }

    fn json_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "oneOf": [
                { "type": "integer", "not": { "const": 0 } },
                {
                    "type": "string",
                    "description": "\"num-cpus\", or an arithmetic expression over integers and num-cpus using +, -, *, /, parentheses, min(...), and max(...), such as \"2 * num-cpus\""
                }
            ]
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{core::NextestConfig, utils::test_helpers::*};
    use camino_tempfile::tempdir;
    use indoc::indoc;
    use nextest_filtering::ParseContext;
    use test_case::test_case;

    #[test_case(
        indoc! {r#"
            [profile.custom]
            test-threads = -1
        "#},
        Some(get_num_cpus() - 1)

        ; "negative"
    )]
    #[test_case(
        indoc! {r#"
            [profile.custom]
            test-threads = -1000000
        "#},
        Some(1)

        ; "negative clamped to 1"
    )]
    #[test_case(
        indoc! {r#"
            [profile.custom]
            test-threads = 2
        "#},
        Some(2)

        ; "positive"
    )]
    #[test_case(
        indoc! {r#"
            [profile.custom]
            test-threads = 0
        "#},
        None

        ; "zero"
    )]
    #[test_case(
        indoc! {r#"
            [profile.custom]
            test-threads = "num-cpus"
        "#},
        Some(get_num_cpus())

        ; "num-cpus"
    )]
    #[test_case(
        indoc! {r#"
            [profile.custom]
            test-threads = "max(1, num-cpus / 2)"
        "#},
        Some((get_num_cpus() / 2).max(1))

        ; "expression"
    )]
    #[test_case(
        indoc! {r#"
            [profile.custom]
            test-threads = "num-cpus - 1000000"
        "#},
        Some(1)

        ; "expression clamped to 1"
    )]
    #[test_case(
        indoc! {r#"
            [profile.custom]
            test-threads = "num-cpus +"
        "#},
        None

        ; "invalid expression"
    )]
    fn parse_test_threads_config(config_contents: &str, n_threads: Option<usize>) {
        let workspace_dir = tempdir().unwrap();

        let graph = temp_workspace(&workspace_dir, config_contents);

        let pcx = ParseContext::new(&graph);
        let config = NextestConfig::from_sources(
            graph.workspace().root(),
            &pcx,
            None,
            [],
            &Default::default(),
        );
        match n_threads {
            None => assert!(config.is_err()),
            Some(n) => assert_eq!(
                config
                    .unwrap()
                    .profile("custom")
                    .unwrap()
                    .apply_build_platforms(&build_platforms())
                    .custom_profile()
                    .unwrap()
                    .test_threads()
                    .unwrap()
                    .compute(),
                n,
            ),
        }
    }

    #[test]
    fn parse_test_threads_str() {
        let num_cpus = get_num_cpus();
        let valid = [
            ("1", 1),
            ("4", 4),
            ("num-cpus", num_cpus),
            ("-1", num_cpus.saturating_sub(1).max(1)),
            ("-1000000", 1),
        ];
        for (input, expected) in valid {
            let threads: TestThreads = input
                .parse()
                .unwrap_or_else(|err| panic!("{input:?} should parse: {err}"));
            assert_eq!(threads.compute(), expected, "input: {input:?}");
        }

        let invalid = ["0", "-0", "", "foo", "num_cpus", "1.5"];
        for input in invalid {
            input
                .parse::<TestThreads>()
                .expect_err(&format!("{input:?} should fail to parse"));
        }
    }

    #[test]
    fn parse_test_threads_expr() {
        // Use a fixed number of CPUs so that results are deterministic.
        const NUM_CPUS: usize = 8;

        // (input, expected display, expected value)
        let valid = [
            ("num-cpus - 4", "num-cpus - 4", 4),
            ("num-cpus-4", "num-cpus - 4", 4),
            ("2 * num-cpus", "2 * num-cpus", 16),
            ("num-cpus / 3", "num-cpus / 3", 2),
            ("min(4, num-cpus)", "min(4, num-cpus)", 4),
            ("max(num-cpus, 12)", "max(num-cpus, 12)", 12),
            ("min( 1 , 2,3 )", "min(1, 2, 3)", 1),
            ("max(1, num-cpus - 16)", "max(1, num-cpus - 16)", 1),
            (
                "max(1, (num-cpus - 9) / 2)",
                "max(1, (num-cpus - 9) / 2)",
                1,
            ),
            ("num-cpus - (2 - 1)", "num-cpus - (2 - 1)", 7),
            ("num-cpus - 2 - 1", "num-cpus - 2 - 1", 5),
            ("(num-cpus + 1) * 2", "(num-cpus + 1) * 2", 18),
            ("num-cpus + 1 * 2", "num-cpus + 1 * 2", 10),
            ("((num-cpus))  *  (3)", "num-cpus * 3", 24),
            ("1 + 2 * 3 - 4 / 2", "1 + 2 * 3 - 4 / 2", 5),
            // Results below 1 are clamped to 1.
            ("num-cpus - 8", "num-cpus - 8", 1),
            ("num-cpus - 100", "num-cpus - 100", 1),
            ("num-cpus / 16", "num-cpus / 16", 1),
            ("(num-cpus - 9) / 2", "(num-cpus - 9) / 2", 1),
            ("num-cpus * 0", "num-cpus * 0", 1),
        ];
        for (input, expected_display, expected_value) in valid {
            let threads = TestThreads::parse_with_num_cpus(input, NUM_CPUS)
                .unwrap_or_else(|err| panic!("{input:?} should parse: {err}"));
            assert!(
                matches!(threads, TestThreads::Expr(_)),
                "{input:?} should parse as an expression: {threads:?}"
            );
            assert_eq!(threads.to_string(), expected_display, "input: {input:?}");
            assert_eq!(threads.compute(), expected_value, "input: {input:?}");

            // The displayed form must parse back to the same expression.
            let reparsed = TestThreads::parse_with_num_cpus(expected_display, NUM_CPUS)
                .unwrap_or_else(|err| panic!("{expected_display:?} should reparse: {err}"));
            assert_eq!(reparsed, threads, "input: {input:?}");
        }

        // Trivial expressions are simplified to the corresponding variants.
        let simple = [
            ("(4)", TestThreads::Count(4)),
            (" 4 ", TestThreads::Count(4)),
            ("+4", TestThreads::Count(4)),
            ("-2", TestThreads::Count(6)),
            (" -2 ", TestThreads::Count(6)),
            ("-100", TestThreads::Count(1)),
            ("(num-cpus)", TestThreads::NumCpus),
            ("  num-cpus  ", TestThreads::NumCpus),
        ];
        for (input, expected) in simple {
            let threads = TestThreads::parse_with_num_cpus(input, NUM_CPUS)
                .unwrap_or_else(|err| panic!("{input:?} should parse: {err}"));
            assert_eq!(threads, expected, "input: {input:?}");
        }

        let syntax = |column, message: &str| TestThreadsParseError::Syntax {
            column,
            message: message.to_owned(),
        };
        const EXPECTED_OPERAND: &str =
            "expected an integer, `num-cpus`, `min(...)`, `max(...)`, or `(`";
        const NEGATIVE: &str = "negative numbers are not allowed in expressions \
             (hint: to subtract from the number of CPUs, write `num-cpus - N`)";
        let invalid = [
            ("0", TestThreadsParseError::Zero),
            ("-0", TestThreadsParseError::Zero),
            ("(0)", TestThreadsParseError::Zero),
            ("", syntax(1, EXPECTED_OPERAND)),
            ("foo", syntax(1, EXPECTED_OPERAND)),
            ("num_cpus", syntax(1, EXPECTED_OPERAND)),
            ("num-cpus +", syntax(11, EXPECTED_OPERAND)),
            ("min()", syntax(5, EXPECTED_OPERAND)),
            ("min(1,)", syntax(7, EXPECTED_OPERAND)),
            (
                "1.5",
                syntax(2, "expected an operator or the end of the input"),
            ),
            (
                "num-cpus 4",
                syntax(10, "expected an operator or the end of the input"),
            ),
            ("(num-cpus", syntax(10, "expected an operator or `)`")),
            ("min 4", syntax(5, "expected `(`")),
            ("min(1 2)", syntax(7, "expected an operator, `,`, or `)`")),
            (
                "min(4)",
                syntax(1, "min and max require at least two arguments"),
            ),
            ("max(1, -2)", syntax(8, NEGATIVE)),
            ("num-cpus - -2", syntax(12, NEGATIVE)),
            ("99999999999999999999", syntax(1, "integer is too large")),
            (
                "num-cpus / 0",
                TestThreadsParseError::InvalidDivisor {
                    divisor: "0".to_owned(),
                },
            ),
            (
                "num-cpus / (num-cpus - 4)",
                TestThreadsParseError::InvalidDivisor {
                    divisor: "num-cpus - 4".to_owned(),
                },
            ),
            (
                "num-cpus * 9223372036854775807",
                TestThreadsParseError::Overflow {
                    expr: "num-cpus * 9223372036854775807".to_owned(),
                },
            ),
        ];
        for (input, expected) in invalid {
            let err = TestThreads::parse_with_num_cpus(input, NUM_CPUS)
                .expect_err(&format!("{input:?} should fail to parse"));
            assert_eq!(err, expected, "input: {input:?}");
        }
    }

    #[test]
    fn display_test_threads() {
        assert_eq!(TestThreads::Count(4).to_string(), "4");
        assert_eq!(TestThreads::NumCpus.to_string(), "num-cpus");
    }
}
