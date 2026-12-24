//! Transport reject-reason classification and MPEG-TS discontinuity marking.

use super::TransportError;

/// Map a transport `start` failure onto the reject reason the reconnect policy
/// classifies (permanent vs transient). `Connect` carries the SRT reject code
/// directly; every other failure shape is a transient local error (negative).
pub(crate) fn reconnect_reject_reason(err: &TransportError) -> i32 {
    match err {
        TransportError::Connect(reason) => *reason,
        TransportError::Send(_)
        | TransportError::SendBufferFull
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
pub(super) type Marker = [u8; TS_PACKET_LEN];

/// Why an MPEG-TS discontinuity rewrite could not be applied to a packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiscontinuityError {
    /// Byte 0 was not the `0x47` sync byte — the buffer is not TS-aligned.
    NotSyncByte,
    /// `adaptation_field_control == 0b00` (reserved): no place to carry an
    /// adaptation field, so the bit cannot be expressed.
    ReservedAdaptationControl,
}

/// Set an existing flags byte or return a separate packet to send BEFORE
/// this one. Never make room for flags by displacing media.
pub(crate) fn set_discontinuity_indicator(
    packet: &mut [u8; TS_PACKET_LEN],
) -> Result<Option<Marker>, DiscontinuityError> {
    if packet[0] != TS_SYNC_BYTE {
        return Err(DiscontinuityError::NotSyncByte);
    }
    let afc = packet[3] & TS_AFC_MASK;
    if afc == 0 {
        return Err(DiscontinuityError::ReservedAdaptationControl);
    }
    if afc & 0x20 != 0 && packet[4] != 0 {
        packet[5] |= TS_DISCONTINUITY_BIT;
        return Ok(None);
    }

    // H.222.0 §2.4.3.3: only payload advances continuity. Establish the
    // preceding CC for this PID, including 15 before 0. Copy no start,
    // error, priority or scrambling bits from the original packet.
    let increment = (afc >> 4) & 1;
    let previous = packet[3].wrapping_sub(increment) & 0x0f;
    let mut marker = [0xff; TS_PACKET_LEN];
    marker[..6].copy_from_slice(&[
        TS_SYNC_BYTE,
        packet[1] & 0x1f,
        packet[2],
        0x20 | previous,
        183,
        TS_DISCONTINUITY_BIT,
    ]);
    Ok(Some(marker))
}

/// A short write can leave a suffix starting inside a packet. Never treat
/// bytes inside that payload as a TS header, even if they resemble one.
pub(crate) fn mark_chunk_discontinuous(chunk: &mut [u8]) -> Option<Marker> {
    if !chunk.len().is_multiple_of(TS_PACKET_LEN) {
        return None;
    }
    match set_discontinuity_indicator(chunk.first_chunk_mut()?) {
        Ok(marker) => marker,
        Err(e) => {
            cerastream_core::jlog!(Error, "spool drain: discontinuity rewrite skipped: {e:?}");
            None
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
            TransportError::SendBufferFull,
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
