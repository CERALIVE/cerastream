//! Pure engine value types extracted from `engine.rs` (no behavior change):
//! the transport reject-reason classifier and the in-place MPEG-TS
//! discontinuity rewrite. Re-exported by the parent to preserve paths.

use super::TransportError;

/// Map a transport `start` failure onto the reject reason the reconnect policy
/// classifies (permanent vs transient). `Connect` carries the SRT reject code
/// directly; every other failure shape is a transient local error (negative).
pub(crate) fn reconnect_reject_reason(err: &TransportError) -> i32 {
    match err {
        TransportError::Connect(reason) => *reason,
        TransportError::Send(_)
        | TransportError::Stats(_)
        | TransportError::Resolve(_)
        | TransportError::Property(_)
        | TransportError::NotConnected
        | TransportError::NotImplemented(_)
        | TransportError::ReconnectCancelled => -1,
    }
}

/// Length of one MPEG-TS transport packet (ISO/IEC 13818-1).
pub(crate) const TS_PACKET_LEN: usize = 188;
/// The TS sync byte that opens every transport packet.
const TS_SYNC_BYTE: u8 = 0x47;
/// `discontinuity_indicator` is bit 7 of the adaptation-field flags byte.
pub(crate) const TS_DISCONTINUITY_BIT: u8 = 0x80;
/// `adaptation_field_control` occupies bits 5-4 of TS byte 3; this masks them.
const TS_AFC_MASK: u8 = 0x30;
/// `adaptation_field_control == 0b11` — adaptation field followed by payload.
const TS_AFC_ADAPTATION_PLUS_PAYLOAD: u8 = 0x30;

/// Why an MPEG-TS discontinuity rewrite could not be applied to a packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiscontinuityError {
    /// Byte 0 was not the `0x47` sync byte — the buffer is not TS-aligned.
    NotSyncByte,
    /// `adaptation_field_control == 0b00` (reserved): no place to carry an
    /// adaptation field, so the bit cannot be expressed.
    ReservedAdaptationControl,
}

/// Set the adaptation-field `discontinuity_indicator` (ISO/IEC 13818-1) on one
/// 188-byte TS packet by rewriting its bytes in place — NOT via any GStreamer
/// buffer flag. If the packet already carries an adaptation field with a flags
/// byte, bit 7 of that flags byte is set. If it is payload-only, an adaptation
/// field is grown in place (length=1, flags=0x80) by pushing the payload right
/// two bytes (the last two payload bytes spill — acceptable for the single seam
/// packet); a zero-length adaptation field is grown one byte the same way.
pub(crate) fn set_discontinuity_indicator(
    packet: &mut [u8; TS_PACKET_LEN],
) -> Result<(), DiscontinuityError> {
    if packet[0] != TS_SYNC_BYTE {
        return Err(DiscontinuityError::NotSyncByte);
    }
    match (packet[3] & TS_AFC_MASK) >> 4 {
        // 0b00 — reserved: no adaptation field can be carried.
        0b00 => Err(DiscontinuityError::ReservedAdaptationControl),
        // 0b01 — payload only: promote to adaptation+payload and insert a
        // [length, flags] pair at bytes [4,6), shifting the payload right two.
        0b01 => {
            packet.copy_within(4..TS_PACKET_LEN - 2, 6);
            packet[3] = (packet[3] & !TS_AFC_MASK) | TS_AFC_ADAPTATION_PLUS_PAYLOAD;
            packet[4] = 1;
            packet[5] = TS_DISCONTINUITY_BIT;
            Ok(())
        }
        // 0b10 / 0b11 — adaptation field already present at byte 4.
        _ => {
            if packet[4] == 0 {
                // Zero-length (a lone stuffing byte): grow to one and insert a
                // flags byte at [5], shifting the remainder right one.
                packet.copy_within(5..TS_PACKET_LEN - 1, 6);
                packet[4] = 1;
                packet[5] = TS_DISCONTINUITY_BIT;
            } else {
                packet[5] |= TS_DISCONTINUITY_BIT;
            }
            Ok(())
        }
    }
}

/// Rewrite the first TS packet of `chunk` to carry the adaptation-field
/// `discontinuity_indicator` (Task 30) so the downstream demuxer resets its
/// continuity/PTS expectations across the store-and-forward gap. Applied to
/// EXACTLY the first chunk of a replay; a malformed/short head is left unchanged.
pub(crate) fn mark_chunk_discontinuous(chunk: &mut [u8]) {
    if let Some(head) = chunk.get_mut(..TS_PACKET_LEN) {
        if let Ok(packet) = <&mut [u8; TS_PACKET_LEN]>::try_from(head) {
            if let Err(e) = set_discontinuity_indicator(packet) {
                cerastream_core::jlog!(Error, "spool drain: discontinuity rewrite skipped: {e:?}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_preserves_the_remote_reject_reason() {
        let error = TransportError::Connect(42);

        assert_eq!(reconnect_reject_reason(&error), 42);
    }

    #[test]
    fn every_local_transport_failure_stays_transient() {
        let failures = [
            TransportError::Send(7),
            TransportError::Stats(8),
            TransportError::Resolve("resolve".to_string()),
            TransportError::NotConnected,
            TransportError::NotImplemented("protocol"),
        ];

        assert!(failures
            .iter()
            .all(|error| reconnect_reject_reason(error) == -1));
    }
}
