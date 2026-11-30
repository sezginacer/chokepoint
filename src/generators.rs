//! Value generators for templates: `{{random.int(1, 100)}}`, `{{now.iso(3600)}}`, `{{seq}}`...
//!
//! Arguments are literals only (numbers, quoted strings, true/false) and are checked
//! when the config is loaded, including size limits, so rendering cannot fail or blow up.

use serde_json::{Number, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_LEN: usize = 4096;
const MAX_PICK: usize = 256;
const MAX_DECIMALS: i64 = 10;

static SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy)]
pub enum Charset {
    Alnum,
    Alpha,
    Lower,
    Upper,
    Digits,
    Hex,
}

impl Charset {
    fn chars(self) -> &'static [u8] {
        match self {
            Charset::Alnum => b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789",
            Charset::Alpha => b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz",
            Charset::Lower => b"abcdefghijklmnopqrstuvwxyz",
            Charset::Upper => b"ABCDEFGHIJKLMNOPQRSTUVWXYZ",
            Charset::Digits => b"0123456789",
            Charset::Hex => b"0123456789abcdef",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum TimeFormat {
    Ms,
    Secs,
    Iso,
    Date,
}

#[derive(Debug, Clone)]
pub enum Gen {
    Int { min: i64, max: i64 },
    Float { min: f64, max: f64, decimals: i32 },
    Bool { p_true: f64 },
    Str { len: usize, charset: Charset },
    Uuid,
    Pick(Vec<Value>),
    Seq { start: u64 },
    Now { format: TimeFormat, offset_s: i64 },
}

/// Names a source can start with to be treated as a generator.
pub fn is_generator(s: &str) -> bool {
    let name = s.split('(').next().unwrap_or("").trim();
    name.starts_with("random.") || name.starts_with("now.") || matches!(name, "seq" | "uuid" | "rand" | "now_ms")
}

/// Parses `name` or `name(arg, ...)`. `parse_literal` reads one argument.
pub fn parse(s: &str, parse_literal: impl Fn(&str) -> Result<Value, String>) -> Result<Gen, String> {
    let (name, args) = match s.find('(') {
        Some(i) => {
            let inner = s[i + 1..].strip_suffix(')').ok_or("missing ')' after the arguments")?;
            let args = split_args(inner)?.into_iter().map(&parse_literal).collect::<Result<Vec<_>, _>>()?;
            (s[..i].trim(), args)
        }
        None => (s, vec![]),
    };
    let arity = |lo: usize, hi: usize| {
        if args.len() < lo || args.len() > hi {
            let want = if lo == hi { lo.to_string() } else { format!("{lo} to {hi}") };
            Err(format!("{name} takes {want} argument(s), got {}", args.len()))
        } else {
            Ok(())
        }
    };
    let generator = match name {
        "random.int" => {
            arity(2, 2)?;
            let (min, max) = (int_arg(&args[0], "min")?, int_arg(&args[1], "max")?);
            if min > max {
                return Err(format!("random.int: min ({min}) is greater than max ({max})"));
            }
            Gen::Int { min, max }
        }
        "random.float" => {
            arity(2, 3)?;
            let (min, max) = (float_arg(&args[0], "min")?, float_arg(&args[1], "max")?);
            if min > max {
                return Err(format!("random.float: min ({min}) is greater than max ({max})"));
            }
            let decimals = args.get(2).map(|a| int_arg(a, "decimals")).transpose()?.unwrap_or(2);
            if !(0..=MAX_DECIMALS).contains(&decimals) {
                return Err(format!("random.float: decimals must be 0 to {MAX_DECIMALS}"));
            }
            Gen::Float { min, max, decimals: decimals as i32 }
        }
        "random.bool" => {
            arity(0, 1)?;
            let p_true = args.first().map(|a| float_arg(a, "probability")).transpose()?.unwrap_or(0.5);
            if !(0.0..=1.0).contains(&p_true) {
                return Err("random.bool: probability must be between 0 and 1".into());
            }
            Gen::Bool { p_true }
        }
        "random.string" => {
            arity(1, 2)?;
            let charset = match args.get(1) {
                None => Charset::Alnum,
                Some(Value::String(c)) => match c.as_str() {
                    "alnum" => Charset::Alnum,
                    "alpha" => Charset::Alpha,
                    "lower" => Charset::Lower,
                    "upper" => Charset::Upper,
                    "digits" => Charset::Digits,
                    "hex" => Charset::Hex,
                    other => {
                        return Err(format!(
                            "random.string: unknown charset '{other}'. Use alnum, alpha, lower, upper, digits or hex"
                        ));
                    }
                },
                Some(_) => return Err("random.string: the charset must be a quoted name, e.g. 'digits'".into()),
            };
            Gen::Str { len: len_arg(&args[0])?, charset }
        }
        "random.hex" | "random.digits" => {
            arity(1, 1)?;
            let charset = if name == "random.hex" { Charset::Hex } else { Charset::Digits };
            Gen::Str { len: len_arg(&args[0])?, charset }
        }
        "rand" => {
            arity(0, 0)?;
            Gen::Str { len: 16, charset: Charset::Hex }
        }
        "random.uuid" | "uuid" => {
            arity(0, 0)?;
            Gen::Uuid
        }
        "random.pick" => {
            if args.is_empty() || args.len() > MAX_PICK {
                return Err(format!("random.pick takes 1 to {MAX_PICK} values"));
            }
            Gen::Pick(args)
        }
        "seq" => {
            arity(0, 1)?;
            let start = args.first().map(|a| int_arg(a, "start")).transpose()?.unwrap_or(1);
            Gen::Seq { start: u64::try_from(start).map_err(|_| "seq: start must not be negative")? }
        }
        "now.ms" | "now_ms" | "now.s" | "now.iso" | "now.date" => {
            arity(0, 1)?;
            let format = match name {
                "now.s" => TimeFormat::Secs,
                "now.iso" => TimeFormat::Iso,
                "now.date" => TimeFormat::Date,
                _ => TimeFormat::Ms,
            };
            let offset_s = args.first().map(|a| int_arg(a, "offset in seconds")).transpose()?.unwrap_or(0);
            if offset_s.unsigned_abs() > 100 * 365 * 86_400 {
                return Err("now: offset must be within 100 years".into());
            }
            Gen::Now { format, offset_s }
        }
        _ => {
            return Err(format!(
                "unknown generator '{name}'. Use random.int, random.float, random.bool, random.string, \
                 random.hex, random.digits, random.uuid, random.pick, seq, now.ms, now.s, now.iso or now.date"
            ));
        }
    };
    Ok(generator)
}

fn split_args(s: &str) -> Result<Vec<&str>, String> {
    if s.trim().is_empty() {
        return Ok(vec![]);
    }
    let mut out = Vec::new();
    let mut quote: Option<char> = None;
    let mut start = 0;
    for (i, c) in s.char_indices() {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            (None, ',') => {
                out.push(s[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    if quote.is_some() {
        return Err("unclosed quote in arguments".into());
    }
    out.push(s[start..].trim());
    if out.iter().any(|a| a.is_empty()) {
        return Err("empty argument".into());
    }
    Ok(out)
}

fn int_arg(v: &Value, what: &str) -> Result<i64, String> {
    v.as_i64().ok_or_else(|| format!("{what} must be a whole number, got {v}"))
}

fn float_arg(v: &Value, what: &str) -> Result<f64, String> {
    v.as_f64().filter(|f| f.is_finite()).ok_or_else(|| format!("{what} must be a number, got {v}"))
}

fn len_arg(v: &Value) -> Result<usize, String> {
    match v.as_u64() {
        Some(n) if n >= 1 && n as usize <= MAX_LEN => Ok(n as usize),
        _ => Err(format!("length must be 1 to {MAX_LEN}, got {v}")),
    }
}

impl Gen {
    pub fn generate(&self) -> Value {
        use rand::RngExt;
        let mut rng = rand::rng();
        match self {
            Gen::Int { min, max } => Value::from(rng.random_range(*min..=*max)),
            Gen::Float { min, max, decimals } => {
                let x = if max > min { rng.random_range(*min..=*max) } else { *min };
                let scale = 10f64.powi(*decimals);
                Number::from_f64((x * scale).round() / scale).map_or(Value::Null, Value::Number)
            }
            Gen::Bool { p_true } => Value::Bool(rng.random_bool(*p_true)),
            Gen::Str { len, charset } => {
                let cs = charset.chars();
                Value::String((0..*len).map(|_| cs[rng.random_range(0..cs.len())] as char).collect())
            }
            Gen::Uuid => Value::String(uuid_v4(rng.random())),
            Gen::Pick(values) => values[rng.random_range(0..values.len())].clone(),
            Gen::Seq { start } => Value::from(start + SEQ.fetch_add(1, Ordering::Relaxed)),
            Gen::Now { format, offset_s } => {
                let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
                let ms = now.as_millis() as i64 + offset_s * 1000;
                match format {
                    TimeFormat::Ms => Value::from(ms),
                    TimeFormat::Secs => Value::from(ms.div_euclid(1000)),
                    TimeFormat::Iso => Value::String(iso_utc(ms)),
                    TimeFormat::Date => Value::String(iso_utc(ms)[..10].to_string()),
                }
            }
        }
    }
}

fn uuid_v4(bits: u128) -> String {
    let b = (bits & !(0xF000u128 << 64) & !(0xC000u128 << 48)) | (0x4000u128 << 64) | (0x8000u128 << 48);
    let h = format!("{b:032x}");
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

/// Unix milliseconds to `YYYY-MM-DDTHH:MM:SS.mmmZ`, without a date library.
fn iso_utc(ms: i64) -> String {
    let (secs, millis) = (ms.div_euclid(1000), ms.rem_euclid(1000));
    let (days, sod) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // civil_from_days, Howard Hinnant's algorithm
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{millis:03}Z", sod / 3600, sod % 3600 / 60, sod % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_dates() {
        assert_eq!(iso_utc(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_utc(951_782_400_000), "2000-02-29T00:00:00.000Z");
        assert_eq!(iso_utc(1_795_989_127_376), "2026-11-29T21:52:07.376Z");
        assert_eq!(iso_utc(-1), "1969-12-31T23:59:59.999Z");
    }

    #[test]
    fn uuid_shape() {
        let u = uuid_v4(u128::MAX);
        assert_eq!(u.len(), 36);
        assert_eq!(&u[14..15], "4");
        assert!(matches!(&u[19..20], "8" | "9" | "a" | "b"));
        let u = uuid_v4(0);
        assert_eq!(&u[14..15], "4");
        assert_eq!(&u[19..20], "8");
    }
}
