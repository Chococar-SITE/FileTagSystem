//! The part of CBOR (RFC 8949) that passkeys use. Whoever signs in or adds one
//! decides what is in it, so anything unusual is refused: no lengths left open,
//! no number written longer than it needs to be, no key twice, no tags or
//! fractions, nothing nested deeper than authenticators may (CTAP 2.1 §8).

/// Refused, and why; for our log only.
pub type Checked<T> = Result<T, &'static str>;

#[derive(Debug, PartialEq)]
pub enum Cbor<'a> {
    Int(i64),
    Bytes(&'a [u8]),
    Text(&'a str),
    Bool(bool),
    Array(Vec<Cbor<'a>>),
    Map(Vec<(Cbor<'a>, Cbor<'a>)>),
}

const MAX_DEPTH: u8 = 4;

/// The first `n` bytes of `data`, which goes on after them.
pub fn take<'a>(data: &mut &'a [u8], n: usize) -> Checked<&'a [u8]> {
    let (head, rest) = data.split_at_checked(n).ok_or("cut off")?;
    *data = rest;
    Ok(head)
}

impl<'a> Cbor<'a> {
    /// The item that `data` starts with; `data` goes on after it.
    pub fn read(data: &mut &'a [u8]) -> Checked<Self> {
        Self::nested(data, 0)
    }

    fn nested(data: &mut &'a [u8], depth: u8) -> Checked<Self> {
        if depth > MAX_DEPTH {
            return Err("CBOR: nested too deep");
        }
        let first = take(data, 1)?[0];
        let (kind, short) = (first >> 5, first & 31);
        if kind == 7 {
            return match short {
                20 => Ok(Cbor::Bool(false)),
                21 => Ok(Cbor::Bool(true)),
                _ => Err("CBOR: unknown value"),
            };
        }
        // The number itself, or how much there is of the rest.
        let (n, least) = match short {
            0..=23 => (u64::from(short), 0),
            24..=27 => {
                let mut n = [0; 8];
                let size = 1 << (short - 24);
                n[8 - size..].copy_from_slice(take(data, size)?);
                let least = [24, 1 << 8, 1 << 16, 1 << 32][usize::from(short - 24)];
                (u64::from_be_bytes(n), least)
            }
            _ => return Err("CBOR: length left open"),
        };
        if n < least {
            return Err("CBOR: number not in its shortest form");
        }
        let len = || usize::try_from(n).map_err(|_| "cut off");
        Ok(match kind {
            0 => Cbor::Int(i64::try_from(n).map_err(|_| "CBOR: number too large")?),
            1 => Cbor::Int(-1 - i64::try_from(n).map_err(|_| "CBOR: number too large")?),
            2 => Cbor::Bytes(take(data, len()?)?),
            3 => Cbor::Text(std::str::from_utf8(take(data, len()?)?).map_err(|_| "CBOR: text")?),
            // Every item takes a byte or more: however many there are said to
            // be, this ends with `data`.
            4 => {
                let mut items = Vec::new();
                for _ in 0..n {
                    items.push(Self::nested(data, depth + 1)?);
                }
                Cbor::Array(items)
            }
            5 => {
                let mut items: Vec<(Cbor, Cbor)> = Vec::new();
                for _ in 0..n {
                    let key = Self::nested(data, depth + 1)?;
                    if !matches!(key, Cbor::Int(_) | Cbor::Text(_)) {
                        return Err("CBOR: unusual key");
                    }
                    if items.len() == 32 || items.iter().any(|(k, _)| *k == key) {
                        return Err("CBOR: a key twice, or too many");
                    }
                    items.push((key, Self::nested(data, depth + 1)?));
                }
                Cbor::Map(items)
            }
            _ => return Err("CBOR: tag"),
        })
    }

    /// What a map has under `key`.
    pub fn get(&self, key: &Cbor) -> Option<&Cbor<'a>> {
        match self {
            Cbor::Map(items) => items.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// All of `hex` is one item.
    fn read(hex: &str) -> Checked<String> {
        let bytes = hex::decode(hex).unwrap();
        let mut data = &bytes[..];
        let item = Cbor::read(&mut data)?;
        assert!(data.is_empty(), "{hex}: {} bytes left", data.len());
        Ok(format!("{item:?}"))
    }

    #[test]
    fn reads_what_it_must() {
        for (hex, want) in [
            ("00", "Int(0)"),
            ("17", "Int(23)"),
            ("1818", "Int(24)"),
            ("190100", "Int(256)"),
            ("1a00010000", "Int(65536)"),
            ("1b0000000100000000", "Int(4294967296)"),
            ("1b7fffffffffffffff", "Int(9223372036854775807)"),
            ("26", "Int(-7)"),
            ("382f", "Int(-48)"),
            ("3b7fffffffffffffff", "Int(-9223372036854775808)"),
            ("40", "Bytes([])"),
            ("420102", "Bytes([1, 2])"),
            ("63e6a899", "Text(\"標\")"),
            ("f4", "Bool(false)"),
            ("82f501", "Array([Bool(true), Int(1)])"),
            ("a2010220a0", "Map([(Int(1), Int(2)), (Int(-1), Map([]))])"),
        ] {
            assert_eq!(read(hex).as_deref(), Ok(want), "{hex}");
        }
    }

    #[test]
    fn refuses_everything_else() {
        for hex in [
            "",
            "18",                 // the number is missing
            "1817",               // 23 in two bytes
            "1900ff",             // 255 in three
            "1a0000ffff",         // 65535 in five
            "1b00000000ffffffff", // 2^32 - 1 in nine
            "1b8000000000000000", // larger than an i64
            "3b8000000000000000",
            "1c", // reserved
            "1f", // no such number
            "41", // cut off
            "5bffffffffffffffff",
            "5f4101ff", // open lengths
            "7f6161ff",
            "9f01ff",
            "bf0102ff",
            "ff",
            "61ff", // no UTF-8
            "9bffffffffffffffff",
            "9a7fffffff00",
            "bbffffffffffffffff",
            "a101", // a key alone
            "a201020103",
            "a1400a", // bytes as a key
            "a1810100",
            "c000", // a tag
            "f6",   // null
            "f7",
            "f820",
            "f93c00", // a fraction
            "fb3ff0000000000000",
            "818181818101", // too deep
        ] {
            assert!(read(hex).is_err(), "{hex}: {:?}", read(hex));
        }
        let deep = [0x81; 100_000];
        assert!(Cbor::read(&mut &deep[..]).is_err());
        let mut many = vec![0xb9, 1, 0]; // 256 keys
        many.extend((0..256).flat_map(|i| [0x19, 1 + (i >> 8) as u8, i as u8, 0]));
        assert!(Cbor::read(&mut &many[..]).is_err());
    }
}
