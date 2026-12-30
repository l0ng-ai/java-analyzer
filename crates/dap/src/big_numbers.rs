//! Passive summaries of exact bootstrap JDK big-number implementations.

use std::fmt::Write;

use crate::jdwp::{Value, Vm};

const BIG_INTEGER: &str = "Ljava/math/BigInteger;";
const BIG_DECIMAL: &str = "Ljava/math/BigDecimal;";

/// At most 4096 bits (1234 decimal digits); never read an unbounded array or
/// allocate an unbounded string based on a debuggee's fields.
const MAX_WORDS: i32 = 128;

/// Do not accept subclasses, inherited/shadowed fields or application-defined
/// implementations. Unknown layouts and failed reads keep the generic label.
pub(crate) fn summary(vm: &Vm, id: u64, class: u64, signature: &str) -> Option<String> {
    match signature {
        BIG_INTEGER | BIG_DECIMAL if vm.class_loader(class).ok()? == 0 => {}
        _ => return None,
    }
    if signature == BIG_INTEGER {
        return integer(vm, id, class);
    }

    let fields = vm.fields(class).ok()?;
    let field = |name: &str, signature: &str| {
        fields
            .iter()
            .find(|f| f.name == name && f.signature == signature && !f.is_static())
            .map(|f| f.id)
    };
    let values = vm
        .object_values(
            id,
            &[
                field("intCompact", "J")?,
                field("scale", "I")?,
                field("intVal", BIG_INTEGER)?,
            ],
        )
        .ok()?;
    let [Value::Long(compact), Value::Int(scale), int_val] = values.as_slice() else {
        return None;
    };
    let digits = if *compact != i64::MIN {
        compact.to_string()
    } else {
        // Long.MIN_VALUE is the JDK's INFLATED sentinel, not a compact value.
        // Verify the actual class: BigDecimal can store a BigInteger subclass.
        let inner = int_val.object_id()?;
        let inner_class = vm.object_type(inner).ok()?;
        if vm.class_signature(inner_class).ok()? != BIG_INTEGER
            || vm.class_loader(inner_class).ok()? != 0
        {
            return None;
        }
        integer(vm, inner, inner_class)?
    };
    Some(decimal(&digits, *scale))
}

fn integer(vm: &Vm, id: u64, class: u64) -> Option<String> {
    let fields = vm.fields(class).ok()?;
    let field = |name: &str, signature: &str| {
        fields
            .iter()
            .find(|f| f.name == name && f.signature == signature && !f.is_static())
            .map(|f| f.id)
    };
    let values = vm
        .object_values(id, &[field("signum", "I")?, field("mag", "[I")?])
        .ok()?;
    let [Value::Int(sign), magnitude] = values.as_slice() else {
        return None;
    };
    let array = magnitude.object_id()?;
    if vm.class_signature(vm.object_type(array).ok()?).ok()? != "[I" {
        return None;
    }
    let len = vm.array_length(array).ok()?;
    if !(0..=MAX_WORDS).contains(&len) {
        return None;
    }
    if len == 0 {
        return integer_digits(*sign, &[]);
    }
    let values = vm.array_values(array, 0, len).ok()?;
    if values.len() != len as usize {
        return None;
    }
    let words: Vec<u32> = values
        .into_iter()
        .map(|v| match v {
            Value::Int(word) => Some(word as u32),
            _ => None,
        })
        .collect::<Option<_>>()?;
    integer_digits(*sign, &words)
}

/// unsigned big-endian base-2^32 magnitude -> decimal chunks (base 10^9).
fn integer_digits(sign: i32, words: &[u32]) -> Option<String> {
    if words.is_empty() {
        return (sign == 0).then(|| "0".to_owned());
    }
    if !matches!(sign, -1 | 1) || words[0] == 0 {
        return None;
    }
    let mut chunks: Vec<u32> = Vec::new();
    for &word in words {
        let mut carry = u64::from(word);
        for chunk in &mut chunks {
            let value = (u64::from(*chunk) << 32) | carry;
            *chunk = (value % 1_000_000_000) as u32;
            carry = value / 1_000_000_000;
        }
        while carry != 0 {
            chunks.push((carry % 1_000_000_000) as u32);
            carry /= 1_000_000_000;
        }
    }
    let first = chunks.pop()?;
    let mut out = if sign < 0 {
        "-".to_owned()
    } else {
        String::new()
    };
    write!(out, "{first}").ok()?;
    for chunk in chunks.into_iter().rev() {
        write!(out, "{chunk:09}").ok()?;
    }
    Some(out)
}

/// BigDecimal.toString's canonical form, preserving all digits and scale.
/// Widen the exponent arithmetic so even Integer.MIN_VALUE scale is safe.
fn decimal(unscaled: &str, scale: i32) -> String {
    let (sign, digits) = match unscaled.strip_prefix('-') {
        Some(digits) => ("-", digits),
        None => ("", unscaled),
    };
    let adjusted = digits.len() as i64 - 1 - i64::from(scale);
    if scale == 0 {
        return unscaled.to_owned();
    }
    if scale > 0 && adjusted >= -6 {
        if adjusted >= 0 {
            let point = (adjusted + 1) as usize;
            return format!("{sign}{}.{}", &digits[..point], &digits[point..]);
        }
        // This branch implies at most five leading fractional zeroes.
        return format!("{sign}0.{}{digits}", "0".repeat((-adjusted - 1) as usize));
    }

    let mut out = format!("{sign}{}", &digits[..1]);
    if digits.len() > 1 {
        out.push('.');
        out.push_str(&digits[1..]);
    }
    // Java writes a '+' for non-negative scientific exponents.
    let _ = write!(out, "E{adjusted:+}");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_big_number_formatting() {
        assert_eq!(
            integer_digits(1, &[u32::MAX, u32::MAX]).as_deref(),
            Some("18446744073709551615")
        );
        assert_eq!(
            integer_digits(-1, &[0x8000_0000, 0]).as_deref(),
            Some("-9223372036854775808")
        );
        assert_eq!(integer_digits(0, &[]).as_deref(), Some("0"));
        assert_eq!(integer_digits(0, &[1]), None);
        assert_eq!(integer_digits(1, &[0, 1]), None);
        assert_eq!(integer_digits(-1, &[]), None);
        for (digits, scale, expected) in [
            ("1234500", 4, "123.4500"),
            ("-1234500", 4, "-123.4500"),
            ("1", 6, "0.000001"),
            ("1", 7, "1E-7"),
            ("0", 6, "0.000000"),
            ("0", 7, "0E-7"),
            ("0", -9, "0E+9"),
            ("1", i32::MIN, "1E+2147483648"),
            ("0", i32::MAX, "0E-2147483647"),
            ("123", -1, "1.23E+3"),
        ] {
            assert_eq!(decimal(digits, scale), expected);
        }
    }
}
