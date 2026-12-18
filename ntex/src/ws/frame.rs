use super::proto::{CloseCode, CloseReason, OpCode};
use super::{error::ProtocolError, mask::apply_mask, mask::copy_masked};
use crate::util::{BufMut, BytePage, BytePages, Bytes, BytesMut};

/// Largest payload that is copied together with the frame header, a masked
/// payload is masked while it is copied.
const SMALL_PAYLOAD: usize = 4096;

/// Largest decoded payload that fits inline in `Bytes`.
const INLINE_PAYLOAD: usize = 3 * size_of::<usize>() - 1;

/// WebSocket frame parser.
#[derive(Debug)]
pub struct Parser;

impl Parser {
    #[inline]
    pub(super) fn parse_metadata(
        src: &[u8],
        server: bool,
        max_size: usize,
        allow_rsv1: bool,
    ) -> Result<Option<(usize, bool, bool, OpCode, usize, Option<u32>)>, ProtocolError> {
        let chunk_len = src.len();

        let mut idx = 2;
        if chunk_len < 2 {
            return Ok(None);
        }

        let first = src[0];
        let second = src[1];
        let finished = first & 0x80 != 0;
        let rsv1 = allow_rsv1 && first & 0x40 != 0;
        let reserved = first & if allow_rsv1 { 0x30 } else { 0x70 };
        if reserved != 0 {
            return Err(ProtocolError::ReservedBits(reserved >> 4));
        }

        // check masking
        let masked = second & 0x80 != 0;
        if !masked && server {
            return Err(ProtocolError::UnmaskedFrame);
        } else if masked && !server {
            return Err(ProtocolError::MaskedFrame);
        }

        // Op code
        let raw_opcode = first & 0x0F;
        let opcode =
            OpCode::try_from(raw_opcode).map_err(|()| ProtocolError::InvalidOpcode(raw_opcode))?;
        if opcode.is_control() && !finished {
            return Err(ProtocolError::FragmentedControlFrame(opcode));
        }

        let len = second & 0x7F;
        let length = if len == 126 {
            if chunk_len < 4 {
                return Ok(None);
            }
            let len = usize::from(u16::from_be_bytes(
                TryFrom::try_from(&src[idx..idx + 2]).unwrap(),
            ));
            if len < 126 {
                return Err(ProtocolError::InvalidLengthEncoding);
            }
            idx += 2;
            len
        } else if len == 127 {
            if chunk_len < 10 {
                return Ok(None);
            }
            if src[idx] & 0x80 != 0 {
                return Err(ProtocolError::InvalidLengthEncoding);
            }
            let len = u64::from_be_bytes(TryFrom::try_from(&src[idx..idx + 8]).unwrap());
            if len < 65_536 {
                return Err(ProtocolError::InvalidLengthEncoding);
            }
            if len > max_size as u64 {
                return Err(ProtocolError::Overflow);
            }
            idx += 8;
            len as usize
        } else {
            len as usize
        };

        if opcode.is_control() && length > 125 {
            return Err(ProtocolError::InvalidLength(length));
        }

        // check for max allowed size
        if length > max_size {
            return Err(ProtocolError::Overflow);
        }

        let mask = if server {
            if chunk_len < idx + 4 {
                return Ok(None);
            }

            let mask = u32::from_ne_bytes(TryFrom::try_from(&src[idx..idx + 4]).unwrap());
            idx += 4;
            Some(mask)
        } else {
            None
        };

        Ok(Some((idx, finished, rsv1, opcode, length, mask)))
    }

    /// Parses one WebSocket frame from `src`.
    ///
    /// `server` selects the expected masking direction: server-side parsing
    /// requires masked frames, while client-side parsing rejects them.
    /// `max_size` limits the frame payload size.
    ///
    /// Returns the final-fragment flag, opcode, and optional payload when a
    /// complete frame is available. Returns [`None`] without consuming a
    /// partial frame.
    pub fn parse(
        src: &mut BytesMut,
        server: bool,
        max_size: usize,
    ) -> Result<Option<(bool, OpCode, Option<Bytes>)>, ProtocolError> {
        Ok(Parser::parse_frame(src, server, max_size, false)?
            .map(|(finished, _, opcode, payload)| (finished, opcode, payload)))
    }

    /// Parses one WebSocket frame from `src`, like [`Parser::parse`].
    ///
    /// If `allow_rsv1` is set, the RSV1 bit is accepted and returned after
    /// the final-fragment flag.
    // inlined into the decoder, the frame tuple is not moved
    #[allow(clippy::inline_always)]
    #[inline(always)]
    pub(super) fn parse_frame(
        src: &mut BytesMut,
        server: bool,
        max_size: usize,
        allow_rsv1: bool,
    ) -> Result<Option<(bool, bool, OpCode, Option<Bytes>)>, ProtocolError> {
        // try to parse ws frame metadata
        let Some((idx, finished, rsv1, opcode, length, mask)) =
            Parser::parse_metadata(src, server, max_size, allow_rsv1)?
        else {
            return Ok(None);
        };

        // the frame end can overflow on 32-bit targets with a frame size
        // limit close to `usize::MAX`
        let Some(end) = idx.checked_add(length) else {
            return Err(ProtocolError::Overflow);
        };

        // not enough data
        if src.len() < end {
            return Ok(None);
        }

        // no need for body
        if length == 0 {
            src.advance_to(idx);
            return Ok(Some((finished, rsv1, opcode, None)));
        }

        // unmask
        if let Some(mask) = mask {
            apply_mask(&mut src[idx..end], mask);
        }

        // inline payloads are copied, so `src` is advanced only once
        let payload = if length <= INLINE_PAYLOAD {
            let payload = Bytes::copy_from_slice(&src[idx..end]);
            src.advance_to(end);
            payload
        } else {
            src.advance_to(idx);
            src.split_to(length)
        };
        Ok(Some((finished, rsv1, opcode, Some(payload))))
    }

    /// Parses a close-frame payload.
    ///
    /// Returns [`None`] for an empty payload.
    ///
    /// # Errors
    ///
    /// Returns an error for a one-byte payload, an invalid close status code,
    /// or a description that is not valid UTF-8.
    pub fn parse_close_payload(payload: &[u8]) -> Result<Option<CloseReason>, ProtocolError> {
        if payload.is_empty() {
            return Ok(None);
        }

        if payload.len() == 1 {
            return Err(ProtocolError::InvalidClosePayload);
        }

        let raw_code = u16::from_be_bytes(TryFrom::try_from(&payload[..2]).unwrap());
        let code = CloseCode::from(raw_code);
        if !code.is_valid() {
            return Err(ProtocolError::InvalidCloseCode(raw_code));
        }
        let description = if payload.len() > 2 {
            Some(
                std::str::from_utf8(&payload[2..])
                    .map_err(|_| ProtocolError::InvalidUtf8)?
                    .to_owned(),
            )
        } else {
            None
        };
        Ok(Some(CloseReason { code, description }))
    }

    /// Encodes a WebSocket frame into `dst`.
    ///
    /// `fin` controls the final-fragment bit and `mask` controls whether a new
    /// random masking key is applied.
    ///
    /// # Errors
    ///
    /// Returns an error if a control frame is fragmented or has a payload
    /// larger than 125 bytes.
    pub fn write_message<B>(
        dst: &mut BytePages,
        pl: B,
        op: OpCode,
        fin: bool,
        mask: bool,
    ) -> Result<(), ProtocolError>
    where
        BytePage: From<B>,
    {
        Parser::write_frame::<BytePage>(dst, BytePage::from(pl), op, fin, false, mask)
    }

    /// Encodes a WebSocket frame into `dst`, like [`Parser::write_message`],
    /// `rsv1` sets the RSV1 bit.
    // the small frame path is inlined into the encoder
    #[allow(clippy::inline_always)]
    #[inline(always)]
    pub(super) fn write_frame<B>(
        dst: &mut BytePages,
        payload: B,
        op: OpCode,
        fin: bool,
        rsv1: bool,
        mask: bool,
    ) -> Result<(), ProtocolError>
    where
        B: AsRef<[u8]>,
        BytePage: From<B>,
    {
        let data = payload.as_ref();
        // a small unmasked frame has a 2-byte header
        if !mask && data.len() < 126 && (fin || !op.is_control()) {
            let one = u8::from(op) | (u8::from(fin) << 7) | (u8::from(rsv1) << 6);
            dst.put_slices(&[&[one, data.len() as u8], data]);
            Ok(())
        } else {
            Parser::write_frame_large(dst, BytePage::from(payload), op, fin, rsv1, mask)
        }
    }

    #[inline(never)]
    fn write_frame_large(
        dst: &mut BytePages,
        payload: BytePage,
        op: OpCode,
        fin: bool,
        rsv1: bool,
        mask: bool,
    ) -> Result<(), ProtocolError> {
        if op.is_control() {
            if !fin {
                return Err(ProtocolError::FragmentedControlFrame(op));
            }
            if payload.len() > 125 {
                return Err(ProtocolError::InvalidLength(payload.len()));
            }
        }

        let mut one: u8 = op.into();
        if fin {
            one |= 0x80;
        }
        if rsv1 {
            one |= 0x40;
        }
        let payload_len = payload.len();

        // 2 bytes, then 2 or 8 bytes of big-endian extended length, then
        // the 4-byte masking key
        let mut header = [0u8; 14];
        header[0] = one;
        let mut hlen = 2;
        if payload_len < 126 {
            header[1] = payload_len as u8;
        } else if payload_len <= 65_535 {
            header[1] = 126;
            header[2..4].copy_from_slice(&(payload_len as u16).to_be_bytes());
            hlen = 4;
        } else {
            header[1] = 127;
            header[2..10].copy_from_slice(&(payload_len as u64).to_be_bytes());
            hlen = 10;
        }

        if mask {
            let mask = fastrand::u32(..);
            header[1] |= 0x80;
            header[hlen..hlen + 4].copy_from_slice(&mask.to_ne_bytes());
            dst.put_slice(&header[..hlen + 4]);
            if payload_len <= SMALL_PAYLOAD {
                put_masked(dst, payload.as_ref(), mask);
            } else {
                let mut buf = BytesMut::from(payload);
                apply_mask(&mut buf, mask);
                dst.append::<BytesMut>(buf);
            }
        } else if payload_len <= SMALL_PAYLOAD {
            // copied with the header, as `append` would copy it after the header
            dst.put_slices(&[&header[..hlen], payload.as_ref()]);
        } else {
            dst.put_slice(&header[..hlen]);
            dst.append::<BytePage>(payload);
        }
        Ok(())
    }

    /// Encodes a final close control frame into `dst`.
    ///
    /// # Errors
    ///
    /// Returns an error if the close code cannot be sent or the encoded close
    /// payload would exceed 125 bytes.
    #[inline]
    pub fn write_close(
        dst: &mut BytePages,
        reason: Option<CloseReason>,
        mask: bool,
    ) -> Result<(), ProtocolError> {
        let payload = match reason {
            None => Bytes::new(),
            Some(reason) => {
                if !reason.code.is_valid() || (!mask && matches!(reason.code, CloseCode::Extension))
                {
                    return Err(ProtocolError::InvalidCloseCode(reason.code.into()));
                }
                let mut payload =
                    BytesMut::with_capacity(reason.description.as_ref().map_or(0, String::len) + 2);
                payload.put_u16(u16::from(reason.code));
                if let Some(description) = reason.description {
                    payload.extend_from_slice(description.as_bytes());
                }
                payload.freeze()
            }
        };

        Parser::write_message(dst, payload, OpCode::Close, true, mask)
    }
}

/// Appends `payload` to `dst`, masked with the key `mask`.
///
/// The payload is masked while it is copied into the spare capacity of the
/// pages, the key is rotated when it continues on a new page.
fn put_masked(dst: &mut BytePages, mut payload: &[u8], mask: u32) {
    let mut mask = mask.to_ne_bytes();
    while !payload.is_empty() {
        // SAFETY: only initialized bytes are written to the chunk
        let chunk = unsafe { dst.chunk_mut().as_uninit_slice_mut() };
        let n = chunk.len().min(payload.len());
        copy_masked(chunk, &payload[..n], u32::from_ne_bytes(mask));
        // SAFETY: `copy_masked` initialized the first `n` bytes of the chunk
        unsafe { dst.advance_mut(n) };
        payload = &payload[n..];
        mask.rotate_left(n % 4);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct F {
        finished: bool,
        opcode: OpCode,
        payload: Bytes,
    }

    fn is_none(frm: &Result<Option<(bool, OpCode, Option<Bytes>)>, ProtocolError>) -> bool {
        matches!(*frm, Ok(None))
    }

    fn extract(frm: Result<Option<(bool, OpCode, Option<Bytes>)>, ProtocolError>) -> F {
        match frm {
            Ok(Some((finished, opcode, payload))) => F {
                finished,
                opcode,
                payload: payload.unwrap_or_else(Bytes::new),
            },
            _ => unreachable!("error"),
        }
    }

    /// STATEMENT: Frame parsing waits for payload bytes and preserves text opcode and fragmentation state.
    ///
    /// HOW:
    /// - Parse an incomplete one-byte frame, append its payload, and inspect the decoded frame.
    #[test]
    fn test_parse() {
        let mut buf = BytesMut::from(&[0b0000_0001u8, 0b0000_0001u8][..]);
        assert!(is_none(&Parser::parse(&mut buf, false, 1024)));

        let mut buf = BytesMut::from(&[0b0000_0001u8, 0b0000_0001u8][..]);
        buf.extend(b"1");

        let frame = extract(Parser::parse(&mut buf, false, 1024));
        assert!(!frame.finished);
        assert_eq!(frame.opcode, OpCode::Text);
        assert_eq!(frame.payload.as_ref(), &b"1"[..]);
    }

    /// STATEMENT: Empty text fragments decode without requiring payload bytes.
    ///
    /// HOW:
    /// - Parse a zero-length nonfinal text frame and check opcode, finality, and empty payload.
    #[test]
    fn test_parse_length0() {
        let mut buf = BytesMut::from(&[0b0000_0001u8, 0b0000_0000u8][..]);
        let frame = extract(Parser::parse(&mut buf, false, 1024));
        assert!(!frame.finished);
        assert_eq!(frame.opcode, OpCode::Text);
        assert!(frame.payload.is_empty());
    }

    /// STATEMENT: Unnegotiated reserved frame bits are rejected.
    ///
    /// HOW:
    /// - Set each reserved bit and their combination on a text frame and inspect the reserved-bits error.
    #[test]
    fn test_reserved_bits() {
        for reserved in [0x10, 0x20, 0x40, 0x70] {
            let mut buf = BytesMut::from(&[0x81 | reserved, 0][..]);
            assert!(matches!(
                Parser::parse(&mut buf, false, 1024),
                Err(ProtocolError::ReservedBits(_))
            ));
        }
    }

    /// STATEMENT: Control frames cannot be fragmented or exceed their payload limit.
    ///
    /// HOW:
    /// - Parse a nonfinal ping and an oversized close header and compare specific protocol errors.
    #[test]
    fn test_invalid_control_frames() {
        let mut fragmented = BytesMut::from(&[0x09, 0][..]);
        assert!(matches!(
            Parser::parse(&mut fragmented, false, 1024),
            Err(ProtocolError::FragmentedControlFrame(OpCode::Ping))
        ));

        let mut oversized = BytesMut::from(&[0x88, 126, 0, 126][..]);
        assert!(matches!(
            Parser::parse(&mut oversized, false, 1024),
            Err(ProtocolError::InvalidLength(126))
        ));
    }

    /// STATEMENT: Two-byte extended frame lengths wait for complete input and decode the declared payload.
    ///
    /// HOW:
    /// - Parse an incomplete extended header, then supply a 126-byte text payload and inspect the frame.
    #[test]
    fn test_parse_length2() {
        let mut buf = BytesMut::from(&[0b0000_0001u8, 126u8][..]);
        assert!(is_none(&Parser::parse(&mut buf, false, 1024)));

        let mut buf = BytesMut::from(&[0b0000_0001u8, 126u8][..]);
        buf.extend(&[0u8, 126u8][..]);
        buf.extend(vec![1; 126]);

        let frame = extract(Parser::parse(&mut buf, false, 1024));
        assert!(!frame.finished);
        assert_eq!(frame.opcode, OpCode::Text);
        assert_eq!(frame.payload.len(), 126);
    }

    /// STATEMENT: Eight-byte extended frame lengths support payloads at the 64 KiB boundary.
    ///
    /// HOW:
    /// - Check incomplete-length input returns no frame, then decode a complete 65,536-byte text fragment.
    #[test]
    fn test_parse_length4() {
        let mut buf = BytesMut::from(&[0b0000_0001u8, 127u8][..]);
        assert!(is_none(&Parser::parse(&mut buf, false, 1024)));

        let mut buf = BytesMut::from(&[0b0000_0001u8, 127u8][..]);
        buf.extend(&[0u8, 0u8, 0u8, 0u8, 0u8, 1u8, 0u8, 0u8][..]);
        buf.extend(vec![1; 65_536]);

        let frame = extract(Parser::parse(&mut buf, false, 65_536));
        assert!(!frame.finished);
        assert_eq!(frame.opcode, OpCode::Text);
        assert_eq!(frame.payload.len(), 65_536);
    }

    /// STATEMENT: Frame length encodings must use the shortest legal representation and keep the high bit clear.
    ///
    /// HOW:
    /// - Parse overlong short/medium lengths and a high-bit-set length and expect invalid-length-encoding errors.
    #[test]
    fn test_noncanonical_lengths() {
        let mut short = BytesMut::from(&[0x82, 126, 0, 125][..]);
        assert!(matches!(
            Parser::parse(&mut short, false, usize::MAX),
            Err(ProtocolError::InvalidLengthEncoding)
        ));

        let mut medium = BytesMut::from(&[0x82, 127, 0, 0, 0, 0, 0, 0, 0xff, 0xff][..]);
        assert!(matches!(
            Parser::parse(&mut medium, false, usize::MAX),
            Err(ProtocolError::InvalidLengthEncoding)
        ));

        let mut high_bit = BytesMut::from(&[0x82, 127, 0x80, 0, 0, 0, 0, 1, 0, 0][..]);
        assert!(matches!(
            Parser::parse(&mut high_bit, false, usize::MAX),
            Err(ProtocolError::InvalidLengthEncoding)
        ));
    }

    /// STATEMENT: Masked frames are accepted only from clients and their payload is unmasked correctly.
    ///
    /// HOW:
    /// - Reject a masked frame in client mode, then parse the unchanged buffer in server mode and inspect payload metadata.
    #[test]
    fn test_parse_frame_mask() {
        let mut buf = BytesMut::from(&[0b0000_0001u8, 0b1000_0001u8][..]);
        buf.extend(b"0001");
        buf.extend(b"1");

        assert!(Parser::parse(&mut buf, false, 1024).is_err());

        let frame = extract(Parser::parse(&mut buf, true, 1024));
        assert!(!frame.finished);
        assert_eq!(frame.opcode, OpCode::Text);
        assert_eq!(frame.payload, Bytes::from(vec![1u8]));
    }

    /// STATEMENT: Unmasked frames are accepted only from servers.
    ///
    /// HOW:
    /// - Reject an unmasked frame in server mode, then decode it in client mode and compare the text fragment.
    #[test]
    fn test_parse_frame_no_mask() {
        let mut buf = BytesMut::from(&[0b0000_0001u8, 0b0000_0001u8][..]);
        buf.extend([1u8]);

        assert!(Parser::parse(&mut buf, true, 1024).is_err());

        let frame = extract(Parser::parse(&mut buf, false, 1024));
        assert!(!frame.finished);
        assert_eq!(frame.opcode, OpCode::Text);
        assert_eq!(frame.payload, Bytes::from(vec![1u8]));
    }

    /// STATEMENT: Frame parsing rejects invalid masking and payload lengths above the configured maximum.
    ///
    /// HOW:
    /// - Parse an unmasked payload under server rules, then enforce a zero-size client limit and inspect overflow.
    #[test]
    fn test_parse_frame_max_size() {
        let mut buf = BytesMut::from(&[0b0000_0001u8, 0b0000_0010u8][..]);
        buf.extend([1u8, 1u8]);

        assert!(Parser::parse(&mut buf, true, 1).is_err());

        if let Err(ProtocolError::Overflow) = Parser::parse(&mut buf, false, 0) {
        } else {
            unreachable!("error");
        }
    }

    /// STATEMENT: On 32-bit targets, a frame whose header and payload do not fit in `usize` fails
    /// with `Overflow` instead of panicking, also without a frame size limit.
    ///
    /// HOW:
    /// - For client and server parsing, announce the largest payload whose frame end fits in
    ///   `usize` and expect the parser to wait for data, then one byte more and expect `Overflow`.
    /// - Runs only on 32-bit targets, e.g. `i686-pc-windows-msvc`.
    #[cfg(target_pointer_width = "32")]
    #[test]
    fn test_parse_frame_end_overflow() {
        for server in [false, true] {
            // 2-byte header, 8-byte length and the 4-byte mask of client frames
            let idx = if server { 14 } else { 10 };
            for (length, overflow) in [(usize::MAX - idx, false), (usize::MAX - idx + 1, true)] {
                let mut buf = BytesMut::from(&[0b1000_0010, if server { 0xFF } else { 0x7F }][..]);
                buf.extend((length as u64).to_be_bytes());
                if server {
                    buf.extend([0u8; 4]);
                }

                let res = Parser::parse(&mut buf, server, usize::MAX);
                if overflow {
                    assert!(
                        matches!(res, Err(ProtocolError::Overflow)),
                        "server: {server}"
                    );
                } else {
                    assert!(matches!(res, Ok(None)), "server: {server}");
                }
            }
        }
    }

    /// STATEMENT: Masked frame generation round-trips data and varies generated masking keys.
    ///
    /// HOW:
    /// - Encode and decode the same binary payload several times, checking finality, opcode, and bytes.
    /// - Compare captured mask keys and verify they are not all identical.
    #[test]
    fn test_masked_frames_roundtrip_with_distinct_masks() {
        let mut masks = Vec::new();
        for _ in 0..4 {
            let mut pages = BytePages::default();
            Parser::write_message(&mut pages, Bytes::from("data"), OpCode::Binary, true, true)
                .unwrap();
            let mut buf = BytesMut::from(&Bytes::from(pages)[..]);
            masks.push(buf[2..6].to_vec());

            let frame = extract(Parser::parse(&mut buf, true, 1024));
            assert!(frame.finished);
            assert_eq!(frame.opcode, OpCode::Binary);
            assert_eq!(frame.payload, Bytes::from("data"));
        }
        masks.dedup();
        assert!(masks.len() > 1);
    }

    /// STATEMENT: Ping encoding produces the final control opcode and exact payload length.
    ///
    /// HOW:
    /// - Encode an unmasked ping and compare its entire wire frame.
    #[test]
    fn test_ping_frame() {
        let mut buf = BytePages::default();
        Parser::write_message(&mut buf, Bytes::from("data"), OpCode::Ping, true, false).unwrap();

        let mut v = vec![137u8, 4u8];
        v.extend(b"data");
        assert_eq!(&Bytes::from(buf)[..], &v[..]);
    }

    /// STATEMENT: Pong encoding produces the final control opcode and exact payload length.
    ///
    /// HOW:
    /// - Encode an unmasked pong and compare its entire wire frame.
    #[test]
    fn test_pong_frame() {
        let mut buf = BytePages::default();
        Parser::write_message(&mut buf, Bytes::from("data"), OpCode::Pong, true, false).unwrap();

        let mut v = vec![138u8, 4u8];
        v.extend(b"data");
        assert_eq!(&Bytes::from(buf)[..], &v[..]);
    }

    /// STATEMENT: Close encoding includes a network-order status code followed by the reason text.
    ///
    /// HOW:
    /// - Encode a normal close with a description and compare all header and payload bytes.
    #[test]
    fn test_close_frame() {
        let mut buf = BytePages::default();
        let reason = (CloseCode::Normal, "data");
        Parser::write_close(&mut buf, Some(reason.into()), false).unwrap();

        let mut v = vec![136u8, 6u8, 3u8, 232u8];
        v.extend(b"data");
        assert_eq!(&Bytes::from(buf)[..], &v[..]);
    }

    /// STATEMENT: A close without a reason encodes as an empty final control frame.
    ///
    /// HOW:
    /// - Encode a reasonless close and compare its two wire bytes.
    #[test]
    fn test_empty_close_frame() {
        let mut buf = BytePages::default();
        Parser::write_close(&mut buf, None, false).unwrap();
        assert_eq!(&Bytes::from(buf)[..], &[0x88, 0x00]);
    }

    /// STATEMENT: Close parsing and control-frame encoding reject malformed payloads, invalid codes, and illegal framing.
    ///
    /// HOW:
    /// - Reject one-byte close data, reserved status, invalid UTF-8, oversized ping, and fragmented pong.
    /// - Reject invalid/server-forbidden close codes and a reason exceeding the control payload limit.
    #[test]
    fn test_close_validation() {
        assert!(matches!(
            Parser::parse_close_payload(&[1]),
            Err(ProtocolError::InvalidClosePayload)
        ));
        assert!(matches!(
            Parser::parse_close_payload(&1006u16.to_be_bytes()),
            Err(ProtocolError::InvalidCloseCode(1006))
        ));
        assert!(matches!(
            Parser::parse_close_payload(&[0x03, 0xe8, 0xff]),
            Err(ProtocolError::InvalidUtf8)
        ));

        let mut buf = BytePages::default();
        assert!(matches!(
            Parser::write_message(
                &mut buf,
                Bytes::from(vec![0; 126]),
                OpCode::Ping,
                true,
                false
            ),
            Err(ProtocolError::InvalidLength(126))
        ));
        assert!(matches!(
            Parser::write_message(&mut buf, Bytes::new(), OpCode::Pong, false, false),
            Err(ProtocolError::FragmentedControlFrame(OpCode::Pong))
        ));
        assert!(matches!(
            Parser::write_close(
                &mut buf,
                Some(CloseReason {
                    code: CloseCode::Other(2000),
                    description: None,
                }),
                false
            ),
            Err(ProtocolError::InvalidCloseCode(2000))
        ));
        assert!(matches!(
            Parser::write_close(
                &mut buf,
                Some(CloseReason {
                    code: CloseCode::Extension,
                    description: None,
                }),
                false
            ),
            Err(ProtocolError::InvalidCloseCode(1010))
        ));
        assert!(matches!(
            Parser::write_close(
                &mut buf,
                Some(CloseReason {
                    code: CloseCode::Normal,
                    description: Some("x".repeat(124)),
                }),
                false
            ),
            Err(ProtocolError::InvalidLength(126))
        ));
    }

    /// STATEMENT: Frame parsing handles extended-length overflow, partial masks, and optional close reasons.
    ///
    /// HOW:
    /// - Reject a length above the configured maximum and wait on an incomplete mask key.
    /// - Parse empty and populated close payloads and compare reason fields.
    #[test]
    fn test_parse_edge_cases() {
        // 64-bit length over the max size
        let mut buf = BytesMut::from(&[0x82u8, 127, 0, 0, 0, 0, 0, 1, 0, 0][..]);
        assert!(matches!(
            Parser::parse(&mut buf, false, 65_535),
            Err(ProtocolError::Overflow)
        ));

        // masking key is not received yet
        let mut buf = BytesMut::from(&[0x82u8, 0x81, 1, 2][..]);
        assert!(is_none(&Parser::parse(&mut buf, true, 1024)));

        assert!(Parser::parse_close_payload(&[]).unwrap().is_none());
        let reason = Parser::parse_close_payload(&[0x03, 0xe8, b'o', b'k'])
            .unwrap()
            .unwrap();
        assert_eq!(reason.code, CloseCode::Normal);
        assert_eq!(reason.description.as_deref(), Some("ok"));
    }

    /// STATEMENT: Large binary frames use extended length encoding without altering payload bytes.
    ///
    /// HOW:
    /// - Encode a 70,000-byte frame, inspect its length discriminator, and decode it back to the original payload.
    #[test]
    fn test_large_frame_roundtrip() {
        let payload = Bytes::from(vec![7u8; 70_000]);
        let mut buf = BytePages::default();
        Parser::write_message(&mut buf, payload.clone(), OpCode::Binary, true, false).unwrap();

        let mut buf = BytesMut::from(&Bytes::from(buf)[..]);
        assert_eq!(&buf[..2], &[0x82, 127]);
        let frame = extract(Parser::parse(&mut buf, false, 100_000));
        assert!(frame.finished);
        assert_eq!(frame.opcode, OpCode::Binary);
        assert_eq!(frame.payload, payload);
    }

    /// STATEMENT: Back-to-back frames of every payload size class round-trip, and parsing leaves the next frame at the buffer start.
    ///
    /// HOW:
    /// - For unmasked and masked frames, encode payloads around the inline, 7-bit length, and copied-with-header limits into one buffer.
    /// - Parse the frames in order, compare each payload, and check that the buffer is empty afterwards.
    #[test]
    fn test_frame_sizes_back_to_back() {
        let sizes = [
            5,
            INLINE_PAYLOAD,
            INLINE_PAYLOAD + 1,
            125,
            126,
            SMALL_PAYLOAD,
            SMALL_PAYLOAD + 1,
        ];
        for mask in [false, true] {
            let mut pages = BytePages::default();
            for (byte, size) in (1u8..).zip(sizes) {
                let payload = Bytes::from(vec![byte; size]);
                Parser::write_message(&mut pages, payload, OpCode::Binary, true, mask).unwrap();
            }

            let mut buf = BytesMut::from(&Bytes::from(pages)[..]);
            for (byte, size) in (1u8..).zip(sizes) {
                let frame = extract(Parser::parse(&mut buf, mask, 100_000));
                assert!(frame.finished);
                assert_eq!(frame.opcode, OpCode::Binary);
                assert_eq!(frame.payload, Bytes::from(vec![byte; size]));
            }
            assert!(buf.is_empty());
        }
    }

    /// STATEMENT: A masked frame that continues on a new page round-trips, wherever the page boundary falls in the header, masking key or payload.
    ///
    /// HOW:
    /// - Fill a 4 KiB page so that 1 to 14 bytes of it remain, then encode a masked 64-byte frame of distinct bytes.
    /// - Check that the frame spans two pages, then parse it after the filler and compare the payload.
    #[test]
    fn test_masked_frame_across_pages() {
        let payload: Vec<u8> = (0..64u8).map(|i| i.wrapping_mul(37)).collect();
        for left in 1..=14 {
            let mut pages = BytePages::new(crate::util::BytePageSize::Size4);
            let fill = pages.chunk_mut().len() - left;
            pages.put_slice(&vec![0; fill]);
            Parser::write_message(
                &mut pages,
                Bytes::from(payload.clone()),
                OpCode::Binary,
                true,
                true,
            )
            .unwrap();
            assert_eq!(pages.iter().count(), 2);

            let mut buf = BytesMut::from(&Bytes::from(pages)[fill..]);
            let frame = extract(Parser::parse(&mut buf, true, 1024));
            assert_eq!(
                frame.payload,
                Bytes::from(payload.clone()),
                "{left} bytes left"
            );
            assert!(buf.is_empty());
        }
    }
}
