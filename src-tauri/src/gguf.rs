// The few facts the phone's code reads from a model file: its text and number values, not its word lists.
use std::io::{BufReader, Read, Seek};
use std::path::Path;

use serde_json::{Map, Value, json};

const LONGEST: u64 = 1 << 20;

fn n<const N: usize>(f: &mut impl Read) -> Option<[u8; N]> {
    let mut b = [0u8; N];
    f.read_exact(&mut b).ok()?;
    Some(b)
}
fn text(f: &mut impl Read) -> Option<String> {
    let len = u64::from_le_bytes(n(f)?);
    if len > LONGEST {
        return None;
    }
    let mut v = vec![0u8; len as usize];
    f.read_exact(&mut v).ok()?;
    Some(String::from_utf8_lossy(&v).into_owned())
}
fn size(kind: u32) -> Option<i64> {
    Some(match kind { 0 | 1 | 7 => 1, 2 | 3 => 2, 4..=6 => 4, 10..=12 => 8, _ => return None })
}
fn value(f: &mut (impl Read + Seek), kind: u32) -> Option<Value> {
    Some(match kind {
        4 => json!(u32::from_le_bytes(n(f)?)),
        5 => json!(i32::from_le_bytes(n(f)?)),
        6 => json!(f32::from_le_bytes(n(f)?)),
        7 => json!(n::<1>(f)?[0] != 0),
        8 => json!(text(f)?),
        10 => json!(u64::from_le_bytes(n(f)?)),
        9 => {
            let (inner, count) = (u32::from_le_bytes(n(f)?), u64::from_le_bytes(n(f)?));
            if inner == 8 {
                for _ in 0..count {
                    text(f)?;
                }
            } else {
                f.seek_relative(size(inner)?.checked_mul(i64::try_from(count).ok()?)?).ok()?;
            }
            Value::Null
        }
        k => {
            f.seek_relative(size(k)?).ok()?;
            Value::Null
        }
    })
}

// What could be read before anything odd. An unreadable file gives nothing.
pub fn facts(path: &Path) -> Value {
    let mut out = Map::new();
    let mut read = || {
        let mut f = BufReader::new(std::fs::File::open(path).ok()?);
        if &n::<4>(&mut f)? != b"GGUF" || u32::from_le_bytes(n(&mut f)?) < 2 {
            return None;
        }
        n::<8>(&mut f)?;
        for _ in 0..u64::from_le_bytes(n(&mut f)?) {
            let key = text(&mut f)?;
            let kind = u32::from_le_bytes(n(&mut f)?);
            let v = value(&mut f, kind)?;
            if !v.is_null() {
                out.insert(key, v);
            }
        }
        Some(())
    };
    let _ = read();
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_values_and_steps_over_lists() {
        fn t(v: &mut Vec<u8>, s: &str) {
            v.extend((s.len() as u64).to_le_bytes());
            v.extend(s.as_bytes());
        }
        let mut v = b"GGUF".to_vec();
        v.extend(3u32.to_le_bytes());
        v.extend(0u64.to_le_bytes());
        v.extend(4u64.to_le_bytes());
        t(&mut v, "words"); v.extend(9u32.to_le_bytes()); v.extend(8u32.to_le_bytes()); v.extend(2u64.to_le_bytes()); t(&mut v, "a"); t(&mut v, "bc");
        t(&mut v, "scores"); v.extend(9u32.to_le_bytes()); v.extend(6u32.to_le_bytes()); v.extend(3u64.to_le_bytes()); v.extend([0u8; 12]);
        t(&mut v, "qwen3.context_length"); v.extend(4u32.to_le_bytes()); v.extend(4096u32.to_le_bytes());
        t(&mut v, "tokenizer.chat_template"); v.extend(8u32.to_le_bytes()); t(&mut v, "{{x}}");
        let p = std::env::temp_dir().join(format!("monk-facts-{}.gguf", rand::random::<u64>()));
        std::fs::write(&p, &v).unwrap();
        assert_eq!(super::facts(&p), serde_json::json!({ "qwen3.context_length": 4096, "tokenizer.chat_template": "{{x}}" }));
        std::fs::write(&p, &v[..90]).unwrap();
        super::facts(&p);
        assert_eq!(super::facts(std::path::Path::new("nope")), serde_json::json!({}));
    }
}
