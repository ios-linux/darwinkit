//! Python's text forms where the SDK tools' output carries them: float `repr` / `%g`, string `repr` in error lines, and
//! `float()` / `int()` parsing of attribute values (ibtool, momc and xcstringstool write what the Python originals did)

/// `repr(f64)`: the shortest correctly rounded digits, scientific below 1e-4 and from 1e16
pub fn repr_f64(v: f64) -> String {
    if v.is_nan() {
        return "nan".into();
    }
    if v.is_infinite() {
        return if v > 0.0 { "inf" } else { "-inf" }.into();
    }
    let s = (1..=17).map(|p| format!("{:.*e}", p - 1, v)).find(|s| s.parse::<f64>() == Ok(v)).unwrap_or_else(|| format!("{v:e}"));
    let (mant, exp) = s.split_once('e').unwrap();
    let exp: i32 = exp.parse().unwrap();
    let (neg, mant) = mant.strip_prefix('-').map_or((false, mant), |m| (true, m));
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let sign = if neg { "-" } else { "" };
    if (-4..16).contains(&exp) {
        let n = digits.len() as i32;
        let body = if exp >= 0 {
            let int_len = exp + 1;
            if n <= int_len {
                format!("{digits}{}.0", "0".repeat((int_len - n) as usize))
            } else {
                format!("{}.{}", &digits[..int_len as usize], &digits[int_len as usize..])
            }
        } else {
            format!("0.{}{digits}", "0".repeat((-exp - 1) as usize))
        };
        format!("{sign}{body}")
    } else {
        let m = if digits.len() > 1 { format!("{}.{}", &digits[..1], &digits[1..]) } else { digits };
        format!("{sign}{m}e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs())
    }
}

/// `f"{v:.{prec}g}"` (`prec` significant digits, trailing zeros dropped)
pub fn fmt_g(v: f64, prec: usize) -> String {
    if !v.is_finite() {
        return repr_f64(v);
    }
    let prec = prec.max(1);
    let s = format!("{:.*e}", prec - 1, v);
    let (mant, exp) = s.split_once('e').unwrap();
    let exp: i32 = exp.parse().unwrap();
    let strip = |m: &str| if m.contains('.') { m.trim_end_matches('0').trim_end_matches('.').to_string() } else { m.to_string() };
    if exp < -4 || exp >= prec as i32 {
        return format!("{}e{}{:02}", strip(mant), if exp < 0 { '-' } else { '+' }, exp.abs());
    }
    strip(&format!("{:.*}", (prec as i32 - 1 - exp).max(0) as usize, v))
}

/// `repr(str)`: the quote Python picks and its escapes
pub fn repr_str(s: &str) -> String {
    let q = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(q);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if c == q => {
                out.push('\\');
                out.push(c)
            }
            c if !printable(c) => {
                let n = c as u32;
                out.push_str(&if n < 0x100 {
                    format!("\\x{n:02x}")
                } else if n < 0x10000 {
                    format!("\\u{n:04x}")
                } else {
                    format!("\\U{n:08x}")
                })
            }
            c => out.push(c),
        }
    }
    out.push(q);
    out
}

/// str.isprintable() for one character (control, format, separator and private-use characters are not)
fn printable(c: char) -> bool {
    let n = c as u32;
    !(n < 0x20
        || (0x7f..=0xa0).contains(&n)
        || n == 0xad
        || n == 0x1680
        || (0x2000..=0x200f).contains(&n)
        || (0x2028..=0x202f).contains(&n)
        || (0x205f..=0x206f).contains(&n)
        || n == 0x3000
        || n == 0xfeff
        || (0xfff9..=0xfffb).contains(&n)
        || (0xe000..=0xf8ff).contains(&n)
        || n >= 0xf0000)
}

/// `repr()` of an optional string (`None` when absent)
pub fn repr_opt(s: Option<&str>) -> String {
    s.map_or_else(|| "None".into(), repr_str)
}

/// `repr()` of a list of strings
pub fn repr_list<S: AsRef<str>>(items: &[S]) -> String {
    format!("[{}]", items.iter().map(|s| repr_str(s.as_ref())).collect::<Vec<_>>().join(", "))
}

/// `repr()` of a str -> str dict (an element's attributes)
pub fn repr_dict(items: &[(String, String)]) -> String {
    format!("{{{}}}", items.iter().map(|(k, v)| format!("{}: {}", repr_str(k), repr_str(v))).collect::<Vec<_>>().join(", "))
}

/// Python's numeric literal text: surrounding whitespace dropped, single underscores between digits allowed
fn literal(s: &str) -> Option<String> {
    let t = s.trim();
    let b = t.as_bytes();
    for (i, &c) in b.iter().enumerate() {
        if c == b'_' && !(i > 0 && b[i - 1].is_ascii_digit() && b.get(i + 1).is_some_and(u8::is_ascii_digit)) {
            return None;
        }
    }
    Some(t.replace('_', ""))
}

/// `float(s)`, None where Python raises ValueError
pub fn float(s: &str) -> Option<f64> {
    let t = literal(s)?;
    let body = t.trim_start_matches(['+', '-']);
    let ok =
        matches!(body.to_ascii_lowercase().as_str(), "inf" | "infinity" | "nan") || (!body.is_empty() && body.bytes().all(|c| c.is_ascii_digit() || matches!(c, b'.' | b'e' | b'E' | b'+' | b'-')));
    if !ok || t.len() - body.len() > 1 {
        return None;
    }
    t.parse().ok()
}

/// `int(s)` (base 10), None where Python raises ValueError
pub fn int(s: &str) -> Option<i64> {
    let t = literal(s)?;
    let body = t.strip_prefix(['+', '-']).unwrap_or(&t);
    if body.is_empty() || !body.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    t.parse().ok()
}

/// The f32 a float goes through (`struct.pack("<f", v)`)
pub fn f32_of(v: f64) -> f64 {
    v as f32 as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floats_as_python_writes_them() {
        for (v, r) in [
            (0.1, "0.1"),
            (1e16, "1e+16"),
            (1e-5, "1e-05"),
            (51.5, "51.5"),
            (293.0, "293.0"),
            (0.9027481079101562, "0.9027481079101562"),
            (-0.0, "-0.0"),
            (123456789.0, "123456789.0"),
            (1.5e300, "1.5e+300"),
        ] {
            assert_eq!(repr_f64(v), r);
        }
        for (v, p, g) in [(1.0, 6, "1"), (0.5, 6, "0.5"), (0.9490196078, 3, "0.949"), (1e-5, 3, "1e-05"), (123456.0, 3, "1.23e+05"), (0.333333343267, 10, "0.3333333433"), (100.0, 3, "100")] {
            assert_eq!(fmt_g(v, p), g);
        }
        assert_eq!(float(" 1_0.5 "), Some(10.5));
        assert_eq!(float("1__0"), None);
        assert_eq!(float("abc"), None);
        assert_eq!(int("+7"), Some(7));
        assert_eq!(int("1.5"), None);
    }

    #[test]
    fn strings_as_python_quotes_them() {
        assert_eq!(repr_str("a'b"), "\"a'b\"");
        assert_eq!(repr_str("a'b\""), "'a\\'b\"'");
        assert_eq!(repr_str("x\n\u{a0}é"), "'x\\n\\xa0é'");
        assert_eq!(repr_dict(&[("key".into(), "v".into())]), "{'key': 'v'}");
    }
}
