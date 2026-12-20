//! Recent SRTP datagrams owned by the send thread.

use std::time::{Duration, Instant};

use crate::encode::TILE_COUNT;

const SLOTS: usize = 1024;
const MAX_CAPACITY: usize = 1400;
pub(super) const MAX_AGE: Duration = Duration::from_millis(300);

// Spend at most 5% of original video bytes on repairs across all tiles. Cap the
// burst even after a long loss-free interval. Credit follows encoder output
// as rate control backs off, and neither idle time nor repairs earn credit.
const COST: usize = 20;
const MAX_CREDIT: usize = 16 * MAX_CAPACITY * COST;

struct Packet {
    sent: Instant,
    data: Vec<u8>,
}

pub(super) struct History {
    base: u32,
    tiles: [Vec<Option<Packet>>; TILE_COUNT],
    credit: usize,
}

impl History {
    pub(super) fn new(base: u32) -> Self {
        Self {
            base,
            tiles: std::array::from_fn(|_| std::iter::repeat_with(|| None).take(SLOTS).collect()),
            credit: 0,
        }
    }

    /// The packetizer emits consecutive sequence numbers per tile. Moving its
    /// buffers into rings bounds retained data to about 5.5 MiB, even on IDRs.
    pub(super) fn remember(&mut self, data: Vec<u8>, now: Instant) {
        let ssrc = u32::from_be_bytes(data[8..12].try_into().unwrap());
        let tile = ssrc.wrapping_sub(self.base) as usize;
        let seq = u16::from_be_bytes([data[2], data[3]]);
        self.credit = (self.credit + data.len()).min(MAX_CREDIT);
        self.tiles[tile][usize::from(seq) % SLOTS] =
            (data.capacity() <= MAX_CAPACITY).then_some(Packet { sent: now, data });
    }

    /// Send the original ciphertext and tag verbatim. The receiver can accept
    /// an unseen index still in its replay window, even across sequence wrap.
    /// Taking the slot answers overlapping masks and repeated requests only once.
    pub(super) fn take(&mut self, ssrc: u32, seq: u16, now: Instant) -> Option<Vec<u8>> {
        let tile = self.tiles.get_mut(ssrc.wrapping_sub(self.base) as usize)?;
        let slot = &mut tile[usize::from(seq) % SLOTS];
        let packet = slot.as_ref()?;
        if packet.data[2..4] != seq.to_be_bytes() || now.duration_since(packet.sent) > MAX_AGE {
            return None;
        }
        self.credit = self.credit.checked_sub(packet.data.len() * COST)?;
        Some(slot.take()?.data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hp::srtp::{MASTER_LEN, SrtpContext};

    fn packet(ssrc: u32, seq: u16) -> Vec<u8> {
        let mut data = vec![0; 100];
        data[0] = 0x80;
        data[2..4].copy_from_slice(&seq.to_be_bytes());
        data[8..12].copy_from_slice(&ssrc.to_be_bytes());
        data
    }

    #[test]
    fn lost_packet_across_rollover_keeps_its_original_tag_and_index() {
        let key = [7; MASTER_LEN];
        let mut tx = SrtpContext::new(&key);
        let mut rx = SrtpContext::new(&key);
        let mut history = History::new(u32::MAX);
        let now = Instant::now();
        let mut lost = Vec::new();
        for seq in (65510..=65535).chain([0, 1]) {
            let mut data = packet(0, seq);
            tx.protect_rtp(&mut data).unwrap();
            history.remember(data.clone(), now);
            if seq == 65535 {
                lost = data;
            } else {
                rx.unprotect_rtp(&mut data).unwrap();
            }
        }
        assert!(history.take(4, 65535, now).is_none());
        assert!(history.take(u32::MAX, 65535, now).is_none());
        let mut repair = history.take(0, 65535, now).unwrap();
        assert_eq!(repair, lost);
        rx.unprotect_rtp(&mut repair).unwrap();
        assert_eq!(repair, packet(0, 65535));
        assert!(history.take(0, 65535, now).is_none());
    }

    #[test]
    fn ring_overwrite_age_and_allocation_limits() {
        let mut history = History::new(7);
        let now = Instant::now();
        for seq in 0..=SLOTS as u16 {
            history.remember(packet(7, seq), now);
        }
        assert!(history.take(7, 0, now).is_none());
        assert!(history.take(7, SLOTS as u16, now).is_some());
        let mut oversized = packet(7, 10);
        oversized.reserve(MAX_CAPACITY);
        history.remember(oversized, now);
        assert!(history.take(7, 10, now).is_none());
        assert!(
            history
                .take(7, 1, now + MAX_AGE + Duration::from_millis(1))
                .is_none()
        );
    }

    #[test]
    fn repairs_share_a_byte_budget_across_tiles_and_cannot_refill_it() {
        let mut history = History::new(7);
        let now = Instant::now();
        for seq in 0..19 {
            history.remember(packet(7, seq), now);
        }
        assert!(history.take(7, 0, now).is_none());
        history.remember(packet(8, 0), now);
        assert!(history.take(8, 0, now).is_some());
        assert!(history.take(7, 0, now).is_none());
        for seq in 1..=320 {
            let mut data = packet(8, seq);
            data.resize(MAX_CAPACITY, 0);
            history.remember(data, now);
        }
        for seq in 1..=16 {
            assert!(history.take(8, seq, now).is_some());
        }
        assert!(history.take(8, 17, now).is_none());
    }
}
