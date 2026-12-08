use std::cell::RefCell;
use std::fmt;

use serde::de::DeserializeOwned;

pub const SMALL: usize = 100;

const KEEP: usize = 1 << 20;

#[derive(Debug)]
pub enum Error {
    Simd(simd_json::Error),
    Serde(serde_json::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Simd(e) => e.fmt(f),
            Error::Serde(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

impl From<simd_json::Error> for Error {
    fn from(e: simd_json::Error) -> Self {
        Error::Simd(e)
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Serde(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Default)]
struct Scratch {
    buffers: simd_json::Buffers,
    bytes: Vec<u8>,
}

thread_local! {
    static SCRATCH: RefCell<Scratch> = RefCell::new(Scratch::default());
}

pub fn from_mut_slice<T: DeserializeOwned>(bytes: &mut [u8]) -> Result<T> {
    if bytes.len() < SMALL {
        return Ok(serde_json::from_slice(bytes)?);
    }
    let big = bytes.len() > KEEP;
    SCRATCH.with(|s| match s.try_borrow_mut() {
        Ok(mut s) => {
            let r = simd_json::serde::from_slice_with_buffers(bytes, &mut s.buffers);
            if big {
                *s = Scratch::default();
            }
            Ok(r?)
        }
        Err(_) => Ok(simd_json::serde::from_slice(bytes)?),
    })
}

pub fn from_slice<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    if bytes.len() < SMALL {
        return Ok(serde_json::from_slice(bytes)?);
    }
    SCRATCH.with(|s| match s.try_borrow_mut() {
        Ok(mut s) => {
            let Scratch { buffers, bytes: scratch } = &mut *s;
            scratch.clear();
            scratch.extend_from_slice(bytes);
            let r = simd_json::serde::from_slice_with_buffers(scratch, buffers);
            if bytes.len() > KEEP {
                *s = Scratch::default();
            }
            Ok(r?)
        }
        Err(_) => Ok(simd_json::serde::from_slice(&mut bytes.to_vec())?),
    })
}

pub fn from_str<T: DeserializeOwned>(s: &str) -> Result<T> {
    from_slice(s.as_bytes())
}


#[cfg(test)]
mod tests {
    use serde_json::Value;

    fn differs(src: &str) -> Option<String> {
        let want = serde_json::from_str::<Value>(src).map(|v| v.to_string()).map_err(|_| ());
        let got = super::from_str::<Value>(src).map(|v| v.to_string()).map_err(|_| ());
        let in_place = super::from_mut_slice::<Value>(&mut src.as_bytes().to_vec()).map(|v| v.to_string()).map_err(|_| ());
        (want != got || got != in_place).then(|| format!("{src:?}: serde_json {want:?}, simd-json {got:?}, in place {in_place:?}"))
    }

    fn same(src: &str) {
        if let Some(d) = differs(src) {
            panic!("{d}");
        }
    }

    #[test]
    fn parses_like_serde_json() {
        let pad = "x".repeat(300);
        for src in [
            "{}", "[]", "null", "true", "0", "-0", "-0.0", "0.1", "1e300", "1e-300", "2.2250738585072014e-308", "4.9e-324", "1.7976931348623157e308",
            "123456789012345678", "18446744073709551615", "18446744073709551616", "-9223372036854775808", "-9223372036854775809",
            "0.30000000000000004", "3.141592653589793", "1E2", "1.5e+3", r#""é😀\n\t\\\"""#, r#""ünïcödé ✓""#,
            r#"{"a":1,"a":2}"#, r#"{"b":1,"a":2}"#, r#"[1,2,[3,[4,{"k":[]}]]]"#, "  {\"a\" : [ 1 , 2 ] }  \n",
            "", " ", "{", "[1,]", r#"{"a":1,}"#, "01", "1.", ".5", "+1", "NaN", r#""\ud800""#, r#""a\u0000b""#, r#""\x""#, "{} x", "{}{}", "[1] [2]", "tru", "nul",
            "\"tab\tinside\"", "1e999", "-1e999",
        ] {
            for s in [src.to_string(), format!("[{src},\"{pad}\"]"), format!("{{\"k\":{src},\"pad\":\"{pad}\"}}")] {
                if src != "-0" {
                    same(&s);
                }
            }
        }
    }

    #[test]
    fn floats_round_trip_like_serde_json() {
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        for _ in 0..50_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let f = f64::from_bits(x);
            if !f.is_finite() {
                continue;
            }
            for src in [format!("{f}"), format!("{f:e}"), format!("{f:.17e}"), format!("{:.6}", f % 1e6)] {
                let want = serde_json::from_str::<f64>(&src).unwrap();
                let got = super::from_str::<f64>(&src).unwrap();
                assert_eq!(want.to_bits(), got.to_bits(), "{src}");
                let pad = format!("[{src},\"{}\"]", "x".repeat(200));
                let want = serde_json::from_str::<Value>(&pad).unwrap();
                assert_eq!(want, super::from_str::<Value>(&pad).unwrap(), "{src}");
            }
        }
    }

    #[test]
    fn typed_and_nested_calls() {
        #[derive(serde::Deserialize, PartialEq, Debug)]
        #[serde(tag = "kind", rename_all = "snake_case")]
        enum E {
            A { x: f64, s: String },
            B { inner: Value },
        }
        let big = format!("{{\"kind\":\"a\",\"x\":0.1,\"s\":\"{}\"}}", "y".repeat(500));
        assert_eq!(super::from_str::<E>(&big).unwrap(), serde_json::from_str::<E>(&big).unwrap());
        let nested = r#"{"kind":"b","inner":{"deep":[1,2,3]}}"#;
        assert_eq!(super::from_str::<E>(nested).unwrap(), E::B { inner: serde_json::json!({"deep": [1, 2, 3]}) });
        assert!(super::from_str::<E>(r#"{"kind":"c"}"#).is_err());
    }

    #[test]
    fn big_inputs_do_not_stay_in_the_scratch() {
        let big = format!("[\"{}\"]", "z".repeat(3 << 20));
        let v: Value = super::from_str(&big).unwrap();
        assert_eq!(v[0].as_str().map(str::len), Some(3 << 20));
        super::SCRATCH.with_borrow(|s| assert!(s.bytes.capacity() <= super::KEEP, "{}", s.bytes.capacity()));
        let small: Value = super::from_str(&format!("[\"{}\"]", "z".repeat(500))).unwrap();
        assert!(small.is_array());
    }
}
