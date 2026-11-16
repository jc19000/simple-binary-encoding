//! SBE primitive types, values and byte order (SBE 1.0, sbe-tool `PrimitiveType`/`PrimitiveValue`).

use std::fmt;

/// Byte order of every multi-byte value of a schema (`byteOrder`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ByteOrder {
    #[default]
    LittleEndian,
    BigEndian,
}

impl ByteOrder {
    /// Reads an unsigned integer of `size` bytes (1, 2, 4 or 8). `None` if out of bounds.
    pub fn read_uint(self, buf: &[u8], at: usize, size: u32) -> Option<u64> {
        let end = at.checked_add(size as usize)?;
        let bytes = buf.get(at..end)?;
        let mut v: u64 = 0;
        match self {
            ByteOrder::LittleEndian => {
                for b in bytes.iter().rev() {
                    v = (v << 8) | u64::from(*b);
                }
            }
            ByteOrder::BigEndian => {
                for b in bytes {
                    v = (v << 8) | u64::from(*b);
                }
            }
        }
        Some(v)
    }

    /// Appends the `size` low bytes of `v`.
    pub fn write_uint(self, out: &mut Vec<u8>, v: u64, size: u32) {
        let bytes = v.to_le_bytes();
        let n = size as usize;
        match self {
            ByteOrder::LittleEndian => out.extend_from_slice(&bytes[..n]),
            ByteOrder::BigEndian => out.extend(bytes[..n].iter().rev()),
        }
    }
}

/// SBE primitive encoding types.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Primitive {
    Char,
    Int8,
    Int16,
    Int32,
    Int64,
    Uint8,
    Uint16,
    Uint32,
    Uint64,
    Float,
    Double,
}

impl Primitive {
    pub const ALL: [Primitive; 11] = [
        Primitive::Char,
        Primitive::Int8,
        Primitive::Int16,
        Primitive::Int32,
        Primitive::Int64,
        Primitive::Uint8,
        Primitive::Uint16,
        Primitive::Uint32,
        Primitive::Uint64,
        Primitive::Float,
        Primitive::Double,
    ];

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.name() == s)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Primitive::Char => "char",
            Primitive::Int8 => "int8",
            Primitive::Int16 => "int16",
            Primitive::Int32 => "int32",
            Primitive::Int64 => "int64",
            Primitive::Uint8 => "uint8",
            Primitive::Uint16 => "uint16",
            Primitive::Uint32 => "uint32",
            Primitive::Uint64 => "uint64",
            Primitive::Float => "float",
            Primitive::Double => "double",
        }
    }

    /// Encoded size in bytes.
    pub const fn size(self) -> u32 {
        match self {
            Primitive::Char | Primitive::Int8 | Primitive::Uint8 => 1,
            Primitive::Int16 | Primitive::Uint16 => 2,
            Primitive::Int32 | Primitive::Uint32 | Primitive::Float => 4,
            Primitive::Int64 | Primitive::Uint64 | Primitive::Double => 8,
        }
    }

    pub const fn is_unsigned_int(self) -> bool {
        matches!(
            self,
            Primitive::Uint8 | Primitive::Uint16 | Primitive::Uint32 | Primitive::Uint64
        )
    }

    pub const fn is_signed_int(self) -> bool {
        matches!(
            self,
            Primitive::Int8 | Primitive::Int16 | Primitive::Int32 | Primitive::Int64
        )
    }

    pub const fn is_float(self) -> bool {
        matches!(self, Primitive::Float | Primitive::Double)
    }

    /// Mask of the encoded bits.
    pub const fn mask(self) -> u64 {
        match self.size() {
            8 => u64::MAX,
            n => (1u64 << (n * 8)) - 1,
        }
    }

    /// Default `nullValue` of the SBE specification.
    pub const fn default_null(self) -> PrimValue {
        match self {
            Primitive::Char => PrimValue::UInt(0),
            Primitive::Int8 => PrimValue::Int(i8::MIN as i64),
            Primitive::Int16 => PrimValue::Int(i16::MIN as i64),
            Primitive::Int32 => PrimValue::Int(i32::MIN as i64),
            Primitive::Int64 => PrimValue::Int(i64::MIN),
            Primitive::Uint8 => PrimValue::UInt(u8::MAX as u64),
            Primitive::Uint16 => PrimValue::UInt(u16::MAX as u64),
            Primitive::Uint32 => PrimValue::UInt(u32::MAX as u64),
            Primitive::Uint64 => PrimValue::UInt(u64::MAX),
            Primitive::Float | Primitive::Double => PrimValue::Float(f64::NAN),
        }
    }

    /// Default `minValue` of the SBE specification.
    pub const fn default_min(self) -> PrimValue {
        match self {
            Primitive::Char => PrimValue::UInt(0x20),
            Primitive::Int8 => PrimValue::Int(i8::MIN as i64 + 1),
            Primitive::Int16 => PrimValue::Int(i16::MIN as i64 + 1),
            Primitive::Int32 => PrimValue::Int(i32::MIN as i64 + 1),
            Primitive::Int64 => PrimValue::Int(i64::MIN + 1),
            Primitive::Uint8 | Primitive::Uint16 | Primitive::Uint32 | Primitive::Uint64 => {
                PrimValue::UInt(0)
            }
            Primitive::Float => PrimValue::Float(-(f32::MAX as f64)),
            Primitive::Double => PrimValue::Float(-f64::MAX),
        }
    }

    /// Default `maxValue` of the SBE specification.
    pub const fn default_max(self) -> PrimValue {
        match self {
            Primitive::Char => PrimValue::UInt(0x7E),
            Primitive::Int8 => PrimValue::Int(i8::MAX as i64),
            Primitive::Int16 => PrimValue::Int(i16::MAX as i64),
            Primitive::Int32 => PrimValue::Int(i32::MAX as i64),
            Primitive::Int64 => PrimValue::Int(i64::MAX),
            Primitive::Uint8 => PrimValue::UInt(u8::MAX as u64 - 1),
            Primitive::Uint16 => PrimValue::UInt(u16::MAX as u64 - 1),
            Primitive::Uint32 => PrimValue::UInt(u32::MAX as u64 - 1),
            Primitive::Uint64 => PrimValue::UInt(u64::MAX - 1),
            Primitive::Float => PrimValue::Float(f32::MAX as f64),
            Primitive::Double => PrimValue::Float(f64::MAX),
        }
    }

    /// Parses a literal (`nullValue`, `validValue`, constant...) of this type.
    /// A `char` literal is a single ASCII character, as in sbe-tool.
    pub fn parse_value(self, s: &str) -> Result<PrimValue, String> {
        let s = s.trim();
        let bad = || format!("invalid {} literal {s:?}", self.name());
        match self {
            Primitive::Char => match s.as_bytes() {
                [b] if b.is_ascii() => Ok(PrimValue::UInt(u64::from(*b))),
                _ => Err(bad()),
            },
            Primitive::Int8 | Primitive::Int16 | Primitive::Int32 | Primitive::Int64 => {
                let v: i64 = s.parse().map_err(|_| bad())?;
                let bits = self.size() * 8;
                let (lo, hi) = if bits == 64 {
                    (i64::MIN, i64::MAX)
                } else {
                    (-(1i64 << (bits - 1)), (1i64 << (bits - 1)) - 1)
                };
                if v < lo || v > hi {
                    return Err(bad());
                }
                Ok(PrimValue::Int(v))
            }
            Primitive::Uint8 | Primitive::Uint16 | Primitive::Uint32 | Primitive::Uint64 => {
                let v: u64 = s.parse().map_err(|_| bad())?;
                if v > self.mask() {
                    return Err(bad());
                }
                Ok(PrimValue::UInt(v))
            }
            Primitive::Float | Primitive::Double => {
                // Java's Double.parseDouble spellings, plus Rust's.
                let v = match s {
                    "NaN" => f64::NAN,
                    "Infinity" | "+Infinity" => f64::INFINITY,
                    "-Infinity" => f64::NEG_INFINITY,
                    _ => s.parse::<f64>().map_err(|_| bad())?,
                };
                if self == Primitive::Float && v.is_finite() && v.abs() > f64::from(f32::MAX) {
                    return Err(bad());
                }
                Ok(PrimValue::Float(v))
            }
        }
    }

    /// Wire bit pattern (`size` low bytes) of a value of this type.
    pub fn raw_bits(self, v: PrimValue) -> u64 {
        match (self, v) {
            (Primitive::Float, PrimValue::Float(f)) => u64::from((f as f32).to_bits()),
            (Primitive::Double, PrimValue::Float(f)) => f.to_bits(),
            (_, PrimValue::Int(i)) => (i as u64) & self.mask(),
            (_, PrimValue::UInt(u)) => u & self.mask(),
            (_, PrimValue::Float(f)) => (f as i64 as u64) & self.mask(),
        }
    }

    /// Value of a wire bit pattern of this type.
    pub fn from_raw(self, raw: u64) -> PrimValue {
        match self {
            Primitive::Float => PrimValue::Float(f64::from(f32::from_bits(raw as u32))),
            Primitive::Double => PrimValue::Float(f64::from_bits(raw)),
            p if p.is_signed_int() => {
                let shift = 64 - p.size() * 8;
                PrimValue::Int(((raw << shift) as i64) >> shift)
            }
            _ => PrimValue::UInt(raw & self.mask()),
        }
    }
}

impl fmt::Display for Primitive {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A primitive value: signed integers as `Int`, unsigned integers and `char` as `UInt`,
/// `float`/`double` as `Float`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PrimValue {
    Int(i64),
    UInt(u64),
    Float(f64),
}

impl PrimValue {
    /// Integer view, for range checks between integer values (`None` for floats or
    /// unsigned values above `i64::MAX`).
    pub fn as_i128(self) -> Option<i128> {
        match self {
            PrimValue::Int(i) => Some(i128::from(i)),
            PrimValue::UInt(u) => Some(i128::from(u)),
            PrimValue::Float(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_nulls_follow_the_spec() {
        assert_eq!(Primitive::Uint64.size(), 8);
        assert_eq!(Primitive::Char.size(), 1);
        assert_eq!(Primitive::Int8.default_null(), PrimValue::Int(-128));
        assert_eq!(
            Primitive::Uint32.default_null(),
            PrimValue::UInt(0xFFFF_FFFF)
        );
        assert_eq!(
            Primitive::Uint64.raw_bits(Primitive::Uint64.default_null()),
            u64::MAX
        );
        assert_eq!(Primitive::Int16.raw_bits(PrimValue::Int(-1)), 0xFFFF);
        assert!(matches!(Primitive::Double.default_null(), PrimValue::Float(f) if f.is_nan()));
    }

    #[test]
    fn literals_are_range_checked() {
        assert_eq!(Primitive::Char.parse_value("A"), Ok(PrimValue::UInt(65)));
        assert!(Primitive::Char.parse_value("AB").is_err());
        assert!(Primitive::Int8.parse_value("128").is_err());
        assert_eq!(
            Primitive::Int8.parse_value("-128"),
            Ok(PrimValue::Int(-128))
        );
        assert!(Primitive::Uint8.parse_value("256").is_err());
        assert!(Primitive::Uint8.parse_value("-1").is_err());
        assert_eq!(
            Primitive::Uint64.parse_value("18446744073709551615"),
            Ok(PrimValue::UInt(u64::MAX))
        );
        assert!(
            matches!(Primitive::Float.parse_value("NaN"), Ok(PrimValue::Float(f)) if f.is_nan())
        );
        assert!(Primitive::Float.parse_value("1e300").is_err());
    }

    #[test]
    fn raw_round_trip_sign_extends() {
        for p in [
            Primitive::Int8,
            Primitive::Int16,
            Primitive::Int32,
            Primitive::Int64,
        ] {
            assert_eq!(
                p.from_raw(p.raw_bits(PrimValue::Int(-5))),
                PrimValue::Int(-5)
            );
        }
        assert_eq!(
            Primitive::Float.from_raw(Primitive::Float.raw_bits(PrimValue::Float(1.5))),
            PrimValue::Float(1.5)
        );
    }

    #[test]
    fn byte_order_reads_and_writes() {
        let mut out = Vec::new();
        ByteOrder::BigEndian.write_uint(&mut out, 0x0102, 2);
        ByteOrder::LittleEndian.write_uint(&mut out, 0x0102, 2);
        assert_eq!(out, [1, 2, 2, 1]);
        assert_eq!(ByteOrder::BigEndian.read_uint(&out, 0, 2), Some(0x0102));
        assert_eq!(ByteOrder::LittleEndian.read_uint(&out, 2, 2), Some(0x0102));
        assert_eq!(ByteOrder::LittleEndian.read_uint(&out, 3, 2), None);
        assert_eq!(ByteOrder::LittleEndian.read_uint(&out, usize::MAX, 2), None);
    }
}
