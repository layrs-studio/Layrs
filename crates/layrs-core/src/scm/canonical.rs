use super::error::Result;
use serde::Serialize;
use serde_json::{Serializer, Value, ser::Formatter};
use std::cell::RefCell;
use std::cmp::Ordering;
use std::io::{self, Write};

/// Encodes the RFC 8785 JSON Canonicalization Scheme.
///
/// Rust strings cannot contain unpaired UTF-16 surrogates. Object keys are
/// ordered by their UTF-16 code units as required by JCS. Number formatting is
/// delegated to `serde_jcs`, which implements the ECMAScript representation.
///
/// The value is written straight to the output, without a JSON tree: `Jcs`
/// puts the entries of each object in order when it closes.
pub fn canonical_json<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    let output = RefCell::new(Vec::new());
    value.serialize(&mut Serializer::with_formatter(
        Output(&output),
        Jcs {
            output: &output,
            objects: Vec::new(),
            entries: Vec::new(),
        },
    ))?;
    Ok(output.into_inner())
}

/// `canonical_json` of a JSON value already built.
pub fn canonical_json_value(value: &Value) -> Result<Vec<u8>> {
    canonical_json(value)
}

struct Output<'a>(&'a RefCell<Vec<u8>>);

impl Write for Output<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Jcs<'a> {
    /// What the serializer's writer appends to.
    output: &'a RefCell<Vec<u8>>,
    /// The first of `entries` of each open object.
    objects: Vec<usize>,
    /// Where each entry of the open objects starts, and where its key ends.
    entries: Vec<(usize, usize)>,
}

impl Formatter for Jcs<'_> {
    fn write_f32<W: ?Sized + Write>(&mut self, writer: &mut W, value: f32) -> io::Result<()> {
        self.write_f64(writer, value.into())
    }

    fn write_f64<W: ?Sized + Write>(&mut self, writer: &mut W, value: f64) -> io::Result<()> {
        writer.write_all(&serde_jcs::to_vec(&value)?)
    }

    fn begin_object<W: ?Sized + Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.objects.push(self.entries.len());
        writer.write_all(b"{")
    }

    fn begin_object_key<W: ?Sized + Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if !first {
            writer.write_all(b",")?;
        }
        let start = self.output.borrow().len();
        self.entries.push((start, start));
        Ok(())
    }

    fn end_object_key<W: ?Sized + Write>(&mut self, _: &mut W) -> io::Result<()> {
        if let Some(entry) = self.entries.last_mut() {
            entry.1 = self.output.borrow().len();
        }
        Ok(())
    }

    fn end_object<W: ?Sized + Write>(&mut self, writer: &mut W) -> io::Result<()> {
        let first = self.objects.pop().unwrap_or_default();
        order_entries(&mut self.output.borrow_mut(), &self.entries[first..]);
        self.entries.truncate(first);
        writer.write_all(b"}")
    }
}

/// Puts the `entries` that end `output` in key order. Of a repeated key, the
/// last entry stays, as in a JSON object.
fn order_entries(output: &mut Vec<u8>, entries: &[(usize, usize)]) {
    let compare = |left: &(usize, usize), right: &(usize, usize)| {
        compare_keys(&output[left.0..left.1], &output[right.0..right.1])
    };
    if entries
        .windows(2)
        .all(|pair| compare(&pair[0], &pair[1]).is_lt())
    {
        return;
    }
    let mut order: Vec<usize> = (0..entries.len()).collect();
    order.sort_by(|left, right| compare(&entries[*left], &entries[*right]));
    let start = entries[0].0;
    let mut ordered = Vec::with_capacity(output.len() - start);
    for (position, &index) in order.iter().enumerate() {
        if order
            .get(position + 1)
            .is_some_and(|next| compare(&entries[index], &entries[*next]).is_eq())
        {
            continue;
        }
        if !ordered.is_empty() {
            ordered.push(b',');
        }
        // A comma separates this entry from the one written after it.
        let end = entries
            .get(index + 1)
            .map_or(output.len(), |next| next.0 - 1);
        ordered.extend_from_slice(&output[entries[index].0..end]);
    }
    output.truncate(start);
    output.extend_from_slice(&ordered);
}

/// Orders two quoted keys by the UTF-16 code units of their text.
fn compare_keys(left: &[u8], right: &[u8]) -> Ordering {
    let plain = |key: &[u8]| key.iter().all(|byte| byte.is_ascii() && *byte != b'\\');
    if plain(left) && plain(right) {
        // Their text without the closing quote, which would sort after `!`.
        return left[..left.len() - 1].cmp(&right[..right.len() - 1]);
    }
    let text = |key| serde_json::from_slice::<String>(key).unwrap_or_default();
    text(left).encode_utf16().cmp(text(right).encode_utf16())
}

pub fn domain_separated_bytes(domain: &'static str, payload: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(domain.len() + 1 + payload.len());
    bytes.extend_from_slice(domain.as_bytes());
    bytes.push(0);
    bytes.extend_from_slice(payload);
    bytes
}

pub(crate) fn domain_hash(domain: &'static str, payload: &[u8]) -> blake3::Hash {
    // The hash of `domain_separated_bytes(domain, payload)`, without copying
    // the payload.
    let mut hasher = blake3::Hasher::new();
    hasher.update(domain.as_bytes());
    hasher.update(&[0]);
    hasher.update(payload);
    hasher.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The encoding of the JSON tree of a value, which writing it straight
    /// to the output must match.
    fn reference(value: &Value, output: &mut Vec<u8>) {
        match value {
            Value::Array(values) => {
                output.push(b'[');
                for (index, value) in values.iter().enumerate() {
                    if index != 0 {
                        output.push(b',');
                    }
                    reference(value, output);
                }
                output.push(b']');
            }
            Value::Object(values) => {
                let mut keys: Vec<&String> = values.keys().collect();
                keys.sort_by(|left, right| left.encode_utf16().cmp(right.encode_utf16()));
                output.push(b'{');
                for (index, key) in keys.into_iter().enumerate() {
                    if index != 0 {
                        output.push(b',');
                    }
                    output.extend_from_slice(serde_json::to_string(key).unwrap().as_bytes());
                    output.push(b':');
                    reference(&values[key], output);
                }
                output.push(b'}');
            }
            Value::String(text) => {
                output.extend_from_slice(serde_json::to_string(text).unwrap().as_bytes());
            }
            scalar => output.extend_from_slice(&serde_jcs::to_vec(scalar).unwrap()),
        }
    }

    fn assert_matches_the_reference<T: Serialize>(value: &T) {
        let mut expected = Vec::new();
        reference(&serde_json::to_value(value).unwrap(), &mut expected);
        assert_eq!(
            String::from_utf8(canonical_json(value).unwrap()),
            String::from_utf8(expected)
        );
    }

    #[test]
    fn unordered_nested_and_repeated_keys_are_written_in_utf16_order() {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Inner {
            zeta: Option<u64>,
            alpha: f32,
            bytes: Vec<u8>,
        }
        #[derive(Serialize)]
        #[serde(tag = "kind")]
        enum Kind {
            Unit,
            Named { z: i64, a: Inner },
        }
        #[derive(Serialize)]
        struct Outer {
            z: Vec<Inner>,
            empty: std::collections::BTreeMap<String, u8>,
            #[serde(flatten)]
            flat: Flat,
            a: (Kind, Kind),
            nan: f64,
        }
        #[derive(Serialize)]
        struct Flat {
            y: std::result::Result<u8, String>,
            b: char,
        }
        let inner = |zeta| Inner {
            zeta,
            alpha: 0.1,
            bytes: vec![0, 9, 10, 255],
        };
        assert_matches_the_reference(&Outer {
            z: vec![inner(None), inner(Some(u64::MAX))],
            empty: Default::default(),
            flat: Flat {
                y: Err("no".into()),
                b: '"',
            },
            a: (
                Kind::Unit,
                Kind::Named {
                    z: i64::MIN,
                    a: inner(Some(256)),
                },
            ),
            nan: f64::NAN,
        });

        // Keys written in every rotation: escapes, prefixes, a surrogate pair
        // (UTF-16 orders it before U+FFFD, UTF-8 after) and a repeated key.
        struct Pairs(Vec<(&'static str, u32)>);
        impl Serialize for Pairs {
            fn serialize<S: serde::Serializer>(
                &self,
                serializer: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                serializer.collect_map(self.0.iter().copied())
            }
        }
        let mut pairs: Vec<(&'static str, u32)> = [
            "b",
            "a",
            "a!",
            "a\"",
            "a\\",
            "",
            "\n",
            "é",
            "\u{fffd}",
            "\u{1d11e}",
            "a",
            "Z",
        ]
        .into_iter()
        .zip(0..)
        .collect();
        for _ in 0..pairs.len() {
            pairs.rotate_left(1);
            assert_matches_the_reference(&Pairs(pairs.clone()));
        }
    }

    #[test]
    fn domain_separator_is_exactly_one_nul_byte() {
        assert_eq!(
            domain_separated_bytes("layrs-test-v1", b"payload"),
            b"layrs-test-v1\0payload"
        );
    }

    #[test]
    fn byte_numbers_and_nested_combinations_match_the_general_jcs_formatter() {
        for byte in 0..=255u64 {
            let value = serde_json::json!(byte);
            assert_eq!(
                canonical_json(&value).unwrap(),
                serde_jcs::to_vec(&value).unwrap()
            );
        }
        let all: Vec<u8> = (0..=255).collect();
        let value = serde_json::json!({
            "z": all,
            "a": [{"bytes":all,"empty":[]}, [0,9,10,99,100,255], {"unicode":"é\n𝄞"}],
        });
        assert_eq!(
            canonical_json(&value).unwrap(),
            serde_jcs::to_vec(&value).unwrap()
        );
        for bytes in [
            "-0.0",
            "0.0",
            "1.0",
            "255.0",
            "256",
            "-1",
            "1.5",
            "1e30",
            "1e-30",
            "9007199254740993",
            "18446744073709551615",
        ] {
            let value: serde_json::Value = serde_json::from_str(bytes).unwrap();
            assert_eq!(
                canonical_json(&value).unwrap(),
                serde_jcs::to_vec(&value).unwrap(),
                "{bytes}"
            );
        }
    }
}
