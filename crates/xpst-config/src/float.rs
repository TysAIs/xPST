//! Float rendering for the JSON and YAML writers.
//!
//! A float in a config document reaches a user through `config show --json`,
//! `config export`, `config set` and the dashboard's JSON payloads, so its
//! spelling is part of the output contract: `1767225600.0` must keep its `.0`
//! (a bare `1767225600` reads as an integer), and a value that leaves the
//! fixed-point range must switch to exponent form rather than print twenty
//! digits.
//!
//! Rust's `Display` for `f64` is shortest-round-trip but never uses exponent
//! form, and `{:e}` is shortest-round-trip in exponent form but always uses it.
//! [`render`] takes the digits from `{:e}` and re-places the decimal point, so
//! the mantissa is the shortest one that round-trips and the *style* is chosen
//! by the exponent: fixed point for a decimal exponent in `-4..=15`, exponent
//! form outside it. That is the rule the shipped engine's `repr(float)` follows,
//! and it is what makes `1e20` render as `1e+20` and `1e-7` as `1e-07`.
//!
//! The two callers differ in one character: YAML needs a float to *look* like a
//! float, so an exponent-form value with a single mantissa digit gets a `.0`
//! (`1.0e+20`); JSON does not (`1e+20`). [`render`] takes that as a flag rather
//! than keeping two copies of the digit logic.

/// Render a finite float with `yaml_style` deciding the `.0` insertion.
///
/// Non-finite values are the caller's business: JSON has no spelling for them
/// and YAML has `.inf`/`.nan`, so both are handled where the document is
/// written rather than here.
#[must_use]
pub fn render(value: f64, yaml_style: bool) -> String {
    // `{:e}` is shortest-round-trip in scientific form: `1.5e0`, `-5e-1`.
    let scientific = format!("{value:e}");
    let (mantissa, exponent) = scientific
        .split_once('e')
        .map(|(mantissa, exponent)| (mantissa, exponent.parse::<i32>().unwrap_or(0)))
        .unwrap_or((scientific.as_str(), 0));
    let negative = mantissa.starts_with('-');
    let digits: String = mantissa
        .trim_start_matches('-')
        .chars()
        .filter(|ch| *ch != '.')
        .collect();
    let sign = if negative { "-" } else { "" };

    if (-4..16).contains(&exponent) {
        let mut text = String::new();
        text.push_str(sign);
        if exponent >= 0 {
            let point = exponent as usize + 1;
            if digits.len() <= point {
                text.push_str(&digits);
                text.push_str(&"0".repeat(point - digits.len()));
                text.push_str(".0");
            } else {
                text.push_str(&digits[..point]);
                text.push('.');
                text.push_str(&digits[point..]);
            }
        } else {
            text.push_str("0.");
            text.push_str(&"0".repeat((-exponent - 1) as usize));
            text.push_str(&digits);
        }
        return text;
    }

    let mut text = String::new();
    text.push_str(sign);
    text.push_str(&digits[..1]);
    if digits.len() > 1 {
        text.push('.');
        text.push_str(&digits[1..]);
    } else if yaml_style {
        text.push_str(".0");
    }
    text.push('e');
    text.push(if exponent < 0 { '-' } else { '+' });
    text.push_str(&format!("{:02}", exponent.abs()));
    text
}

/// A float as JSON spells it: `1e+20`, `1767225600.0`.
#[must_use]
pub fn json(value: f64) -> String {
    render(value, false)
}

/// A float as a YAML scalar spells it: `1.0e+20`, `1767225600.0`.
#[must_use]
pub fn yaml(value: f64) -> String {
    render(value, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_point_inside_the_exponent_window() {
        assert_eq!(json(2.0), "2.0");
        assert_eq!(json(1.5), "1.5");
        assert_eq!(json(-0.5), "-0.5");
        assert_eq!(json(0.1), "0.1");
        assert_eq!(json(1e15), "1000000000000000.0");
        assert_eq!(json(1767225600.0), "1767225600.0");
        assert_eq!(json(1e-5), "1e-05");
    }

    #[test]
    fn exponent_form_outside_the_window() {
        assert_eq!(json(1e20), "1e+20");
        assert_eq!(json(1e-7), "1e-07");
        assert_eq!(json(1e16), "1e+16");
        assert_eq!(json(-1.5e20), "-1.5e+20");
    }

    #[test]
    fn yaml_keeps_a_float_looking_like_a_float() {
        assert_eq!(yaml(1e20), "1.0e+20");
        assert_eq!(yaml(1e-7), "1.0e-07");
        assert_eq!(yaml(1.5e20), "1.5e+20");
        // Inside the window the two styles agree.
        assert_eq!(yaml(2.0), "2.0");
        assert_eq!(yaml(1767225600.0), "1767225600.0");
    }
}
