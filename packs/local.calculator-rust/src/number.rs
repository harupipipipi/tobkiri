use crate::CalculatorError;
use num_bigint::{BigInt, BigUint, Sign};
use num_integer::Integer;
use num_traits::{ToPrimitive, Zero};
use ordered_python_compat::{PyValue, pystr};
use rustpython_parser::ast::{Constant, Operator};

const MAX_INTEGER_BITS: u64 = 4096;
const MAX_EXPONENT: u32 = 100;

pub(crate) enum Number {
    Integer(BigInt),
    Float(f64),
}

impl Number {
    pub(crate) fn literal(value: Constant) -> Result<Self, CalculatorError> {
        match value {
            Constant::Int(value) => Self::bounded_integer(value),
            Constant::Float(value) => Self::bounded_float(value),
            _ => Err(CalculatorError::ResultRange),
        }
    }

    pub(crate) fn negated(self) -> Self {
        match self {
            Self::Integer(value) => Self::Integer(-value),
            Self::Float(value) => Self::Float(-value),
        }
    }

    pub(crate) fn binary(self, operator: Operator, right: Self) -> Result<Self, CalculatorError> {
        if operator == Operator::Pow && right.exponent_exceeds_limit() {
            return Err(CalculatorError::Exponent);
        }
        match (self, right) {
            (Self::Integer(left), Self::Integer(right)) => integers(operator, left, right),
            (left, right) => floats(operator, left.into_float()?, right.into_float()?),
        }
    }

    pub(crate) fn render(self) -> String {
        match self {
            Self::Integer(value) => value.to_string(),
            Self::Float(value) => pystr(&PyValue::Float(value)),
        }
    }

    fn bounded_integer(value: BigInt) -> Result<Self, CalculatorError> {
        if value.bits() > MAX_INTEGER_BITS {
            return Err(CalculatorError::ResultRange);
        }
        Ok(Self::Integer(value))
    }

    fn bounded_float(value: f64) -> Result<Self, CalculatorError> {
        if !value.is_finite() {
            return Err(CalculatorError::ResultRange);
        }
        Ok(Self::Float(value))
    }

    fn exponent_exceeds_limit(&self) -> bool {
        match self {
            Self::Integer(value) => value.magnitude() > &BigUint::from(MAX_EXPONENT),
            Self::Float(value) => value.abs() > f64::from(MAX_EXPONENT),
        }
    }

    fn into_float(self) -> Result<f64, CalculatorError> {
        match self {
            Self::Float(value) => Ok(value),
            Self::Integer(value) => integer_as_float(&value),
        }
    }
}

fn integer_as_float(value: &BigInt) -> Result<f64, CalculatorError> {
    value
        .to_f64()
        .filter(|value| value.is_finite())
        .ok_or(CalculatorError::ArithmeticRange)
}

fn integers(operator: Operator, left: BigInt, right: BigInt) -> Result<Number, CalculatorError> {
    use Operator::{Add, Div, FloorDiv, Mod, Mult, Pow, Sub};
    let value = match operator {
        Add => left + right,
        Sub => left - right,
        Mult => {
            if !left.is_zero() && !right.is_zero() && left.bits() + right.bits() > MAX_INTEGER_BITS
            {
                return Err(CalculatorError::Product);
            }
            left * right
        }
        Div | FloorDiv | Mod if right.is_zero() => return Err(CalculatorError::ArithmeticRange),
        Div => return Number::bounded_float(integer_ratio(&left, &right)?),
        FloorDiv => left.div_floor(&right),
        Mod => left.mod_floor(&right),
        Pow if right.sign() == Sign::Minus => {
            return floats(Pow, integer_as_float(&left)?, integer_as_float(&right)?);
        }
        Pow => {
            let exponent = right.to_u32().ok_or(CalculatorError::Exponent)?;
            if left.bits() * u64::from(exponent) > MAX_INTEGER_BITS {
                return Err(CalculatorError::Power);
            }
            left.pow(exponent)
        }
        _ => return Err(CalculatorError::Syntax),
    };
    Number::bounded_integer(value)
}

fn floats(operator: Operator, left: f64, right: f64) -> Result<Number, CalculatorError> {
    use Operator::{Add, Div, FloorDiv, Mod, Mult, Pow, Sub};
    let value = match operator {
        Add => left + right,
        Sub => left - right,
        Mult => left * right,
        Div | FloorDiv | Mod if right == 0.0 => return Err(CalculatorError::ArithmeticRange),
        Div => left / right,
        FloorDiv => float_floor_division(left, right),
        Mod => float_remainder(left, right),
        Pow => float_power(left, right)?,
        _ => return Err(CalculatorError::Syntax),
    };
    Number::bounded_float(value)
}

fn float_power(base: f64, exponent: f64) -> Result<f64, CalculatorError> {
    if base == 0.0 && exponent < 0.0 {
        return Err(CalculatorError::ArithmeticRange);
    }
    if base < 0.0 && exponent.fract() != 0.0 {
        return Err(CalculatorError::ResultRange);
    }
    #[cfg(all(feature = "component", target_arch = "wasm32"))]
    let result = crate::component::platform_power(base, exponent);
    #[cfg(not(all(feature = "component", target_arch = "wasm32")))]
    let result = base.powf(exponent);
    if result.is_infinite() {
        return Err(CalculatorError::ArithmeticRange);
    }
    Ok(result)
}

fn float_remainder(left: f64, right: f64) -> f64 {
    let remainder = left % right;
    if remainder == 0.0 {
        return 0.0_f64.copysign(right);
    }
    if remainder.is_sign_negative() != right.is_sign_negative() {
        return remainder + right;
    }
    remainder
}

fn float_floor_division(left: f64, right: f64) -> f64 {
    let remainder = left % right;
    let mut quotient = (left - remainder) / right;
    if remainder != 0.0 && remainder.is_sign_negative() != right.is_sign_negative() {
        quotient -= 1.0;
    }
    if quotient == 0.0 {
        return 0.0_f64.copysign(left / right);
    }
    let mut floor = quotient.floor();
    if quotient - floor > 0.5 {
        floor += 1.0;
    }
    floor
}

// Python's integer true division rounds the ratio itself. Converting each
// integer to a float first loses precision and even rejects some finite ratios.
fn integer_ratio(numerator: &BigInt, denominator: &BigInt) -> Result<f64, CalculatorError> {
    const FRACTION_BITS: i64 = 52;
    const SUBNORMAL_EXPONENT: i64 = -1022;
    const MAX_EXPONENT: i64 = 1023;
    const LEADING_BIT: u64 = 1 << FRACTION_BITS;
    let negative = (numerator.sign() == Sign::Minus) != (denominator.sign() == Sign::Minus);
    let sign_bits = u64::from(negative) << 63;
    let numerator = numerator.magnitude();
    let denominator = denominator.magnitude();
    if numerator.is_zero() {
        return Ok(f64::from_bits(sign_bits));
    }

    let mut exponent = numerator.bits() as i64 - denominator.bits() as i64;
    let below_power_of_two = if exponent >= 0 {
        numerator < &(denominator << exponent)
    } else {
        &(numerator << -exponent) < denominator
    };
    exponent -= i64::from(below_power_of_two);
    if exponent < SUBNORMAL_EXPONENT - FRACTION_BITS - 1 {
        return Ok(f64::from_bits(sign_bits));
    }

    exponent = exponent.max(SUBNORMAL_EXPONENT);
    let shift = FRACTION_BITS - exponent;
    let (quotient, residue, divisor) = if shift >= 0 {
        let (quotient, residue) = (numerator << shift).div_rem(denominator);
        (quotient, residue, denominator.clone())
    } else {
        let divisor = denominator << -shift;
        let (quotient, residue) = numerator.div_rem(&divisor);
        (quotient, residue, divisor)
    };
    let mut mantissa = quotient.to_u64().ok_or(CalculatorError::ArithmeticRange)?;
    let doubled = residue << 1u32;
    if doubled > divisor || (doubled == divisor && mantissa % 2 == 1) {
        mantissa += 1;
    }
    if mantissa == LEADING_BIT * 2 {
        exponent += 1;
        mantissa >>= 1;
    }
    if exponent > MAX_EXPONENT {
        return Err(CalculatorError::ArithmeticRange);
    }
    let bits = if mantissa < LEADING_BIT {
        mantissa
    } else {
        (((exponent + MAX_EXPONENT) as u64) << FRACTION_BITS) | (mantissa - LEADING_BIT)
    };
    Ok(f64::from_bits(sign_bits | bits))
}
