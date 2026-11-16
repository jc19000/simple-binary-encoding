//! How SBE messages are laid out in one buffer (a datagram, a file record, a message-queue
//! payload...).
//!
//! - [`Envelope::Single`]: the buffer is exactly one SBE message (header included).
//! - [`Envelope::U16LengthPrefixed`]: the buffer is a sequence of length-prefixed messages,
//!   `[u16 length][SBE message][u16 length][SBE message]...`. The prefix byte order and
//!   whether it counts the SBE header are configurable; [`Envelope::U16_DEFAULT`] is a
//!   little-endian prefix covering the whole message, header included.
//!
//! Splitting is allocation-free and total: a truncated or inconsistent envelope yields an
//! [`EnvelopeError`], then the iteration stops.

use std::fmt;

use crate::primitive::ByteOrder;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum LengthCovers {
    /// The prefix is the length of the whole SBE message, header included (default).
    #[default]
    Message,
    /// The prefix excludes the SBE message header.
    Body,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Envelope {
    #[default]
    Single,
    U16LengthPrefixed {
        byte_order: ByteOrder,
        covers: LengthCovers,
    },
}

impl Envelope {
    /// Little-endian prefix covering the whole message: the default of the multi-message form.
    pub const U16_DEFAULT: Envelope = Envelope::U16LengthPrefixed {
        byte_order: ByteOrder::LittleEndian,
        covers: LengthCovers::Message,
    };

    /// Whether the buffer may hold several messages.
    pub fn is_multi(self) -> bool {
        matches!(self, Envelope::U16LengthPrefixed { .. })
    }

    /// Splits `value` into SBE messages. `header_size` is the SBE header length of the schema.
    pub fn split(self, value: &[u8], header_size: u32) -> EnvelopeIter<'_> {
        EnvelopeIter {
            envelope: self,
            value,
            header_size: header_size as usize,
            pos: 0,
            index: 0,
            done: false,
        }
    }

    /// Appends one framed message (`[prefix] message`).
    pub fn write_frame(
        self,
        out: &mut Vec<u8>,
        message: &[u8],
        header_size: u32,
    ) -> Result<(), EnvelopeError> {
        match self {
            Envelope::Single => out.extend_from_slice(message),
            Envelope::U16LengthPrefixed { byte_order, covers } => {
                let len = match covers {
                    LengthCovers::Message => message.len(),
                    LengthCovers::Body => message.len().checked_sub(header_size as usize).ok_or(
                        EnvelopeError::LengthBelowHeader {
                            at: out.len(),
                            len: message.len(),
                            header: header_size,
                        },
                    )?,
                };
                let len16 = u16::try_from(len).map_err(|_| EnvelopeError::TooLong { len })?;
                byte_order.write_uint(out, u64::from(len16), 2);
                out.extend_from_slice(message);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvelopeError {
    /// Length-prefixed envelope with no message at all.
    Empty,
    /// Fewer than 2 bytes left for a length prefix at `at`.
    TruncatedPrefix { at: usize },
    /// The prefix at `at` announces `len` bytes but only `available` remain.
    TruncatedMessage {
        at: usize,
        len: usize,
        available: usize,
    },
    /// The prefix at `at` announces a message shorter than the SBE header.
    LengthBelowHeader { at: usize, len: usize, header: u32 },
    /// Encoder only: a message longer than a u16 prefix can express.
    TooLong { len: usize },
}

impl fmt::Display for EnvelopeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EnvelopeError::Empty => write!(f, "empty envelope"),
            EnvelopeError::TruncatedPrefix { at } => write!(f, "truncated length prefix at {at}"),
            EnvelopeError::TruncatedMessage { at, len, available } => {
                write!(
                    f,
                    "message at {at} announces {len} bytes, {available} available"
                )
            }
            EnvelopeError::LengthBelowHeader { at, len, header } => {
                write!(
                    f,
                    "message at {at} announces {len} bytes, below the {header}-byte header"
                )
            }
            EnvelopeError::TooLong { len } => {
                write!(f, "message of {len} bytes exceeds a u16 prefix")
            }
        }
    }
}

impl std::error::Error for EnvelopeError {}

/// Iterator over `(index in envelope, SBE message bytes)`.
pub struct EnvelopeIter<'a> {
    envelope: Envelope,
    value: &'a [u8],
    header_size: usize,
    pos: usize,
    index: u32,
    done: bool,
}

impl<'a> EnvelopeIter<'a> {
    fn fail(&mut self, e: EnvelopeError) -> Option<Result<(u32, &'a [u8]), EnvelopeError>> {
        self.done = true;
        Some(Err(e))
    }
}

impl<'a> Iterator for EnvelopeIter<'a> {
    type Item = Result<(u32, &'a [u8]), EnvelopeError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let Envelope::U16LengthPrefixed { byte_order, covers } = self.envelope else {
            self.done = true;
            return Some(Ok((0, self.value)));
        };
        let at = self.pos;
        let rest = self.value.get(at..).unwrap_or_default();
        if rest.is_empty() {
            self.done = true;
            return if self.index == 0 {
                Some(Err(EnvelopeError::Empty))
            } else {
                None
            };
        }
        let Some(prefix) = byte_order.read_uint(rest, 0, 2) else {
            return self.fail(EnvelopeError::TruncatedPrefix { at });
        };
        let prefix = prefix as usize;
        let len = match covers {
            LengthCovers::Message => {
                if prefix < self.header_size {
                    return self.fail(EnvelopeError::LengthBelowHeader {
                        at,
                        len: prefix,
                        header: self.header_size as u32,
                    });
                }
                prefix
            }
            LengthCovers::Body => prefix + self.header_size,
        };
        let Some(msg) = rest.get(2..2 + len) else {
            return self.fail(EnvelopeError::TruncatedMessage {
                at,
                len,
                available: rest.len() - 2,
            });
        };
        let index = self.index;
        self.index += 1;
        self.pos = at + 2 + len;
        Some(Ok((index, msg)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(env: Envelope, v: &[u8]) -> Vec<Result<(u32, Vec<u8>), EnvelopeError>> {
        env.split(v, 8)
            .map(|r| r.map(|(i, m)| (i, m.to_vec())))
            .collect()
    }

    fn msg(n: usize, fill: u8) -> Vec<u8> {
        vec![fill; n]
    }

    #[test]
    fn single_yields_the_value() {
        assert_eq!(
            collect(Envelope::Single, b"abc"),
            [Ok((0, b"abc".to_vec()))]
        );
    }

    #[test]
    fn prefixed_round_trip_all_variants() {
        for byte_order in [ByteOrder::LittleEndian, ByteOrder::BigEndian] {
            for covers in [LengthCovers::Message, LengthCovers::Body] {
                let env = Envelope::U16LengthPrefixed { byte_order, covers };
                let msgs = [msg(8, 1), msg(20, 2), msg(300, 3)];
                let mut out = Vec::new();
                for m in &msgs {
                    env.write_frame(&mut out, m, 8).expect("frame");
                }
                let got = collect(env, &out);
                let want: Vec<_> = msgs
                    .iter()
                    .enumerate()
                    .map(|(i, m)| Ok((i as u32, m.clone())))
                    .collect();
                assert_eq!(got, want, "{env:?}");
            }
        }
    }

    #[test]
    fn default_prefix_is_little_endian_whole_message() {
        let mut out = Vec::new();
        Envelope::U16_DEFAULT
            .write_frame(&mut out, &msg(258, 0), 8)
            .expect("frame");
        assert_eq!(&out[..2], &[2, 1]);
    }

    #[test]
    fn errors_instead_of_panics() {
        let env = Envelope::U16_DEFAULT;
        assert_eq!(collect(env, &[]), [Err(EnvelopeError::Empty)]);
        assert_eq!(
            collect(env, &[9]),
            [Err(EnvelopeError::TruncatedPrefix { at: 0 })]
        );
        assert_eq!(
            collect(env, &[4, 0, 0, 0, 0, 0]),
            [Err(EnvelopeError::LengthBelowHeader {
                at: 0,
                len: 4,
                header: 8
            })]
        );
        let mut v = vec![8, 0];
        v.extend(msg(8, 7));
        v.extend([10, 0, 1, 2]);
        assert_eq!(
            collect(env, &v),
            [
                Ok((0, msg(8, 7))),
                Err(EnvelopeError::TruncatedMessage {
                    at: 10,
                    len: 10,
                    available: 2
                })
            ]
        );
        v.truncate(10);
        v.push(0);
        assert_eq!(
            collect(env, &v),
            [
                Ok((0, msg(8, 7))),
                Err(EnvelopeError::TruncatedPrefix { at: 10 })
            ]
        );
        let body = Envelope::U16LengthPrefixed {
            byte_order: ByteOrder::LittleEndian,
            covers: LengthCovers::Body,
        };
        assert_eq!(
            body.write_frame(&mut Vec::new(), &msg(3, 0), 8),
            Err(EnvelopeError::LengthBelowHeader {
                at: 0,
                len: 3,
                header: 8
            })
        );
        assert_eq!(
            env.write_frame(&mut Vec::new(), &msg(70_000, 0), 8),
            Err(EnvelopeError::TooLong { len: 70_000 })
        );
    }

    #[test]
    fn arbitrary_bytes_never_panic() {
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        for _ in 0..2000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let n = (seed % 40) as usize;
            let v: Vec<u8> = (0..n).map(|i| (seed >> (i % 8 * 8)) as u8 % 24).collect();
            for covers in [LengthCovers::Message, LengthCovers::Body] {
                let env = Envelope::U16LengthPrefixed {
                    byte_order: ByteOrder::LittleEndian,
                    covers,
                };
                let total: usize = env.split(&v, 8).flatten().map(|(_, m)| m.len() + 2).sum();
                assert!(total <= v.len());
            }
        }
    }
}
