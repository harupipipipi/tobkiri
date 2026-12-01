//! The bounded Calculator operation used by the original local tool.

#[cfg(all(feature = "component", target_arch = "wasm32"))]
mod component;
mod expression;
mod number;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::fmt::{self, Display, Formatter};

/// An input, syntax, or arithmetic error from the original Calculator.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CalculatorError {
    /// The operation payload differs from the Calculator contract.
    InvalidPayload,
    /// The expression must be nonempty, bounded ASCII text.
    BoundedText,
    /// The expression is outside the allowed grammar.
    Syntax,
    /// The parsed expression contains too many nodes.
    Nodes,
    /// The expression is nested too deeply.
    Depth,
    /// The operand or result does not fit the supported numeric domain.
    ResultRange,
    /// The arithmetic operation failed.
    ArithmeticRange,
    /// The absolute exponent exceeds its limit.
    Exponent,
    /// An integer power exceeds the pre-allocation bound.
    Power,
    /// An integer product exceeds the pre-allocation bound.
    Product,
}

impl Display for CalculatorError {
    fn fmt(&self, out: &mut Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::InvalidPayload => "Calculator invocation payload is invalid",
            Self::BoundedText => "Calculator expression must be bounded ASCII text",
            Self::Syntax => "Unsupported calculator expression",
            Self::Nodes => "Calculator expression has too many operations",
            Self::Depth => "Calculator expression is too deeply nested",
            Self::ResultRange => "Calculator result is outside the supported range",
            Self::ArithmeticRange => "Calculator arithmetic is outside the supported range",
            Self::Exponent => "Calculator exponent is too large",
            Self::Power => "Calculator power is too large",
            Self::Product => "Calculator product is too large",
        })
    }
}

impl std::error::Error for CalculatorError {}

/// Evaluate a supported expression and format the value as the original tool does.
pub fn evaluate(expression: &str) -> Result<String, CalculatorError> {
    expression::parse_and_evaluate(expression).map(|value| value.render())
}

/// Check an expression before asking for approval or settling policy.
pub fn validate(expression: &str) -> Result<(), CalculatorError> {
    expression::parse_and_evaluate(expression).map(|_| ())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Invocation<'a> {
    tool_id: String,
    tool_call_id: String,
    #[serde(borrow)]
    arguments: Arguments<'a>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments<'a> {
    #[serde(borrow)]
    expression: &'a RawValue,
}

#[derive(Serialize)]
struct ToolResult {
    result: String,
    is_error: bool,
    widget: (),
}

/// Run the Calculator provider's exact JSON operation and build its tool result.
pub fn invoke(input: &str) -> Result<String, CalculatorError> {
    let payload: Invocation<'_> =
        serde_json::from_str(input).map_err(|_| CalculatorError::InvalidPayload)?;
    let call = payload.tool_call_id.as_bytes();
    if payload.tool_id != "calculator"
        || !(1..=256).contains(&call.len())
        || !call[0].is_ascii_alphanumeric()
        || !call
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:/-".contains(byte))
    {
        return Err(CalculatorError::InvalidPayload);
    }
    let evaluated = serde_json::from_str::<String>(payload.arguments.expression.get())
        .map_err(|_| CalculatorError::BoundedText)
        .and_then(|expression| evaluate(&expression).map(|result| (expression, result)));
    let output = match evaluated {
        Ok((expression, result)) => ToolResult {
            result: format!("Calculated: {expression} = {result}"),
            is_error: false,
            widget: (),
        },
        Err(error) => ToolResult {
            result: error.to_string(),
            is_error: true,
            widget: (),
        },
    };
    serde_json::to_string(&output).map_err(|_| CalculatorError::InvalidPayload)
}
