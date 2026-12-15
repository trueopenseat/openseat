//! Quantities as the cluster writes them (`64Mi`, `100m`, `1`, `2G`). The
//! API server answers a quantity in its own shortest form (`1000m` comes
//! back as `1`), so two are compared by what they are worth, not by how
//! they are written.

/// What a quantity is worth, in thousandths: `100m` is 100, `1` is 1000,
/// `64Mi` is 67,108,864,000. `None` for a text that is no quantity, or one
/// with a fraction finer than a thousandth.
pub fn milli(text: &str) -> Option<i128> {
    let text = text.trim();
    let split = text
        .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '+' || c == '-'))
        .unwrap_or(text.len());
    let (number, suffix) = text.split_at(split);
    let scale: i128 = match suffix {
        "" => 1000,
        "m" => 1,
        "k" => 1000 * 1000,
        "M" => 1000 * 1000_i128.pow(2),
        "G" => 1000 * 1000_i128.pow(3),
        "T" => 1000 * 1000_i128.pow(4),
        "P" => 1000 * 1000_i128.pow(5),
        "E" => 1000 * 1000_i128.pow(6),
        "Ki" => 1000 * 1024,
        "Mi" => 1000 * 1024_i128.pow(2),
        "Gi" => 1000 * 1024_i128.pow(3),
        "Ti" => 1000 * 1024_i128.pow(4),
        "Pi" => 1000 * 1024_i128.pow(5),
        "Ei" => 1000 * 1024_i128.pow(6),
        _ => return None,
    };
    let (negative, digits) = match number.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, number.strip_prefix('+').unwrap_or(number)),
    };
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    if whole.is_empty() && fraction.is_empty() {
        return None;
    }
    if !whole.bytes().all(|b| b.is_ascii_digit()) || !fraction.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    if whole.len() > 20 || fraction.len() > 12 {
        return None;
    }
    let whole: i128 = if whole.is_empty() {
        0
    } else {
        whole.parse().ok()?
    };
    let mut value = whole.checked_mul(scale)?;
    if !fraction.is_empty() {
        let numerator: i128 = fraction.parse().ok()?;
        let denominator = 10_i128.pow(u32::try_from(fraction.len()).ok()?);
        let part = numerator.checked_mul(scale)?;
        if part % denominator != 0 {
            return None;
        }
        value = value.checked_add(part / denominator)?;
    }
    Some(if negative { -value } else { value })
}

/// Whether two quantities are worth the same. Two texts that are no
/// quantities are equal only when they are the same text.
pub fn same(a: &str, b: &str) -> bool {
    match (milli(a), milli(b)) {
        (Some(x), Some(y)) => x == y,
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantities_are_compared_by_their_worth() {
        assert_eq!(milli("100m"), Some(100));
        assert_eq!(milli("1"), Some(1000));
        assert_eq!(milli("1.5"), Some(1500));
        assert_eq!(milli("64Mi"), Some(64 * 1024 * 1024 * 1000));
        assert_eq!(milli("0.5Gi"), Some(512 * 1024 * 1024 * 1000));
        assert!(same("1000m", "1"));
        assert!(same("1500m", "1.5"));
        assert!(same("1073741824", "1Gi"));
        assert!(same("2000000000", "2G"));
        assert!(!same("1Gi", "1G"));
        assert!(!same("100m", "1"));
        for bad in ["", "m", "1x", "1.2.3", "abc", "1e3", "0.0001m"] {
            assert_eq!(milli(bad), None, "{bad}");
        }
        assert!(same("abc", "abc"));
        assert!(!same("abc", "abd"));
    }
}
