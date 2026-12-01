//! Pure response assembly for the original Gateway route-quote owner.

use ordered_python_compat::{PyValue, dumps_bounded, pystr};

use crate::MAX_OUTPUT_BYTES;

const MAX_IDENTIFIER_CHARS: usize = 512;
const MAX_CURRENCY_CHARS: usize = 16;
const MAX_RATE_CHARS: usize = 128;
const MAX_DECIMAL_ADJUSTED: i64 = 126;
const IDENTITY_FIELDS: [(&str, bool); 5] = [
    ("model_id", true),
    ("provider_instance_id", true),
    ("catalog_provider_instance_id", false),
    ("catalog_revision", true),
    ("pricing_revision", true),
];

/// Assemble route facts after the owner has resolved readiness and provider identity.
///
/// The input is the already resolved route mapping from the Host. Its
/// published rates are the finite floats returned by `resolve_only`; `None` remains
/// a null rate. Other rate representations decline to the owner compatibility path.
pub(crate) fn project_quote_result(value: &PyValue) -> Option<String> {
    if value.as_object()?.len() != IDENTITY_FIELDS.len() + 1 {
        return None;
    }

    let mut fields = IDENTITY_FIELDS
        .iter()
        .map(|(key, required)| identity_field(value, key, *required))
        .collect::<Option<Vec<_>>>()?;
    let source_pricing = value.get("pricing")?;
    if source_pricing.as_object()?.len() != 3 {
        return None;
    }
    let pricing = PyValue::object([
        (
            "input".into(),
            canonical_rate(source_pricing.get("input")?)?,
        ),
        (
            "output".into(),
            canonical_rate(source_pricing.get("output")?)?,
        ),
        (
            "currency".into(),
            quote_currency(source_pricing.get("currency")?)?,
        ),
        ("unit".into(), PyValue::String("usd_per_token".into())),
    ]);

    fields.push(("pricing".into(), pricing));
    let route = PyValue::Object(fields.clone());
    fields.push(("route_binding".into(), route));
    dumps_bounded(&PyValue::Object(fields), MAX_OUTPUT_BYTES).ok()
}

fn identity_field(value: &PyValue, key: &str, required: bool) -> Option<(String, PyValue)> {
    let text = value.get(key)?.as_str()?;
    (text.chars().count() <= MAX_IDENTIFIER_CHARS && (!required || !text.is_empty()))
        .then(|| (key.into(), PyValue::String(text.to_owned())))
}

fn quote_currency(value: &PyValue) -> Option<PyValue> {
    let currency = match value {
        PyValue::String(value) if (1..=MAX_CURRENCY_CHARS).contains(&value.chars().count()) => {
            value
        }
        PyValue::Null | PyValue::String(_) => "USD",
        _ => return None,
    };
    Some(PyValue::String(currency.to_owned()))
}

fn canonical_rate(value: &PyValue) -> Option<PyValue> {
    match value {
        PyValue::Null => Some(PyValue::Null),
        PyValue::Float(value) => Some(
            canonical_float_rate(*value)
                .map(PyValue::String)
                .unwrap_or(PyValue::Null),
        ),
        // Production route resolution supplies only finite floats or None. Keep
        // unsupported compatibility shapes with the original owner.
        _ => None,
    }
}

fn canonical_float_rate(value: f64) -> Option<String> {
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    if value == 0.0 {
        return Some("0".into());
    }

    // `pystr` uses the compatibility crate's CPython float spelling. Parsing that
    // shortest decimal text keeps Decimal(str(value)) exact without binary math.
    let text = pystr(&PyValue::Float(value));
    let (mantissa, explicit_exponent) = match text.split_once('e') {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i64>().ok()?),
        None => (text.as_str(), 0),
    };
    let decimal_position = mantissa.find('.').unwrap_or(mantissa.len()) as i64;
    let digits = mantissa
        .bytes()
        .filter(u8::is_ascii_digit)
        .map(char::from)
        .collect::<String>();
    let coefficient = digits.trim_start_matches('0');
    if coefficient.is_empty() {
        return None;
    }
    let leading_zeroes = digits.len() - coefficient.len();
    let adjusted = explicit_exponent
        .checked_add(decimal_position)?
        .checked_sub(leading_zeroes as i64)?
        .checked_sub(1)?;
    if !(-MAX_DECIMAL_ADJUSTED..=MAX_DECIMAL_ADJUSTED).contains(&adjusted) {
        return None;
    }
    let digits = coefficient.trim_end_matches('0');
    let output = plain_decimal(digits, adjusted)?;
    (output.len() <= MAX_RATE_CHARS).then_some(output)
}

fn plain_decimal(digits: &str, adjusted: i64) -> Option<String> {
    let decimal_position = adjusted.checked_add(1)?;
    let mut output = String::new();
    if decimal_position <= 0 {
        output.push_str("0.");
        output.extend(std::iter::repeat_n(
            '0',
            usize::try_from(-decimal_position).ok()?,
        ));
        output.push_str(digits);
    } else if decimal_position as usize >= digits.len() {
        output.push_str(digits);
        output.extend(std::iter::repeat_n(
            '0',
            usize::try_from(decimal_position - digits.len() as i64).ok()?,
        ));
    } else {
        let split = decimal_position as usize;
        output.push_str(&digits[..split]);
        output.push('.');
        output.push_str(&digits[split..]);
    }
    Some(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ordered_python_compat::loads;

    fn quote_value(pricing: &str) -> String {
        format!(
            r#"{{"model_id":"m","provider_instance_id":"p","catalog_provider_instance_id":"cp","catalog_revision":"catalog-r1","pricing_revision":"pricing-r1","pricing":{pricing}}}"#
        )
    }

    #[test]
    fn quote_assembles_ordered_route_binding_without_readiness() {
        let value = quote_value(r#"{"input":0.000012345,"output":1.23,"currency":"JPY"}"#);
        assert_eq!(
            project_quote_result(&loads(&value).unwrap()).as_deref(),
            Some(
                r#"{"model_id":"m","provider_instance_id":"p","catalog_provider_instance_id":"cp","catalog_revision":"catalog-r1","pricing_revision":"pricing-r1","pricing":{"input":"0.000012345","output":"1.23","currency":"JPY","unit":"usd_per_token"},"route_binding":{"model_id":"m","provider_instance_id":"p","catalog_provider_instance_id":"cp","catalog_revision":"catalog-r1","pricing_revision":"pricing-r1","pricing":{"input":"0.000012345","output":"1.23","currency":"JPY","unit":"usd_per_token"}}}"#
            ),
        );
    }

    #[test]
    fn quote_preserves_float_decimal_edges_and_null_rates() {
        let value =
            loads(r#"{"pricing":{"input":1e-126,"output":null,"currency":"USD"}}"#).unwrap();
        assert_eq!(
            canonical_rate(
                value
                    .get("pricing")
                    .and_then(|pricing| pricing.get("input"))
                    .unwrap()
            ),
            Some(PyValue::String(format!("0.{}1", "0".repeat(125)))),
        );
        assert_eq!(
            canonical_rate(
                value
                    .get("pricing")
                    .and_then(|pricing| pricing.get("output"))
                    .unwrap()
            ),
            Some(PyValue::Null),
        );
        for value in ["1e127", "1e-127", "-0.1"] {
            let parsed = loads(value).unwrap();
            let PyValue::Float(value) = parsed else {
                panic!("test value did not parse as a float");
            };
            assert_eq!(canonical_float_rate(value), None, "{value}");
        }
        let positive_boundary = loads("1e126").unwrap();
        let PyValue::Float(positive_boundary) = positive_boundary else {
            panic!("test value did not parse as a float");
        };
        assert_eq!(
            canonical_float_rate(positive_boundary),
            Some(format!("1{}", "0".repeat(126))),
        );
        let overlong_boundary = loads("1.2345678901234567e-126").unwrap();
        let PyValue::Float(overlong_boundary) = overlong_boundary else {
            panic!("test value did not parse as a float");
        };
        assert_eq!(canonical_float_rate(overlong_boundary), None);
    }

    #[test]
    fn quote_checks_python_identifier_and_currency_character_limits() {
        let oversized_id = "m".repeat(MAX_IDENTIFIER_CHARS + 1);
        let invalid = quote_value(r#"{"input":null,"output":null,"currency":"USD"}"#).replace(
            "\"model_id\":\"m\"",
            &format!("\"model_id\":\"{oversized_id}\""),
        );
        assert!(project_quote_result(&loads(&invalid).unwrap()).is_none());

        let value = quote_value(r#"{"input":null,"output":null,"currency":"12345678901234567"}"#);
        let output = project_quote_result(&loads(&value).unwrap()).unwrap();
        assert!(output.contains(r#""currency":"USD""#));

        let unsupported = quote_value(r#"{"input":"0.1","output":null,"currency":"USD"}"#);
        assert!(project_quote_result(&loads(&unsupported).unwrap()).is_none());
    }
}
