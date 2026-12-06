//! Stock Moonlight Control V2 records, authenticated before startup handling.
//! Uses the modern per-launch AES-GCM C/C nonce domain only.

use aes_gcm::{aead::{Aead, KeyInit}, Aes128Gcm, Nonce};
use zeroize::Zeroizing;

use crate::moonlight_input::{parse_stock_input, InputEvent, InputPacketError};

const MAX_RECORD_BYTES: usize = 4096;
const HEADER_BYTES: usize = 8;
const TAG_BYTES: usize = 16;
const INNER_HEADER_BYTES: usize = 4;
const GEN7_IDR: u16 = 0x0302;
const GEN7_START_B: u16 = 0x0307;
const GEN7_INPUT: u16 = 0x0206;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecordError {
    Frame,
    Authentication,
    Replay,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StartupMessage {
    RequestIdr,
    StartB,
    Input(InputEvent),
    Other,
}

pub(crate) struct ControlReceiver {
    cipher: Aes128Gcm,
    replay: ReplayWindow,
}

impl ControlReceiver {
    pub(crate) fn new(key: &[u8; 16]) -> Self {
        Self { cipher: Aes128Gcm::new_from_slice(key).expect("fixed AES-128 key length"), replay: ReplayWindow::default() }
    }

    pub(crate) fn decode(&mut self, wire: &[u8]) -> Result<StartupMessage, RecordError> {
        let len = wire.len();
        if !(HEADER_BYTES + TAG_BYTES + INNER_HEADER_BYTES..=MAX_RECORD_BYTES).contains(&len)
            || wire[..2] != 1_u16.to_le_bytes()
            || usize::from(u16::from_le_bytes([wire[2], wire[3]])) != len - 4
        {
            return Err(RecordError::Frame);
        }
        let sequence = u32::from_le_bytes(wire[4..8].try_into().expect("checked header"));
        if self.replay.contains_or_expired(sequence) {
            return Err(RecordError::Replay);
        }
        let mut nonce = [0; 12];
        nonce[..4].copy_from_slice(&sequence.to_le_bytes());
        nonce[10..].copy_from_slice(b"CC");
        let mut sealed = Vec::with_capacity(len - HEADER_BYTES);
        sealed.extend_from_slice(&wire[HEADER_BYTES + TAG_BYTES..]);
        sealed.extend_from_slice(&wire[HEADER_BYTES..HEADER_BYTES + TAG_BYTES]);
        let plaintext = Zeroizing::new(
            self.cipher.decrypt(Nonce::from_slice(&nonce), sealed.as_slice())
                .map_err(|_| RecordError::Authentication)?,
        );
        // Even authenticated malformed plaintext consumes its nonce. An
        // unauthenticated high sequence must never advance the window.
        self.replay.mark(sequence);
        let kind = u16::from_le_bytes([plaintext[0], plaintext[1]]);
        let payload = &plaintext[INNER_HEADER_BYTES..];
        if usize::from(u16::from_le_bytes([plaintext[2], plaintext[3]])) != payload.len() {
            return Err(RecordError::Frame);
        }
        match (kind, payload) {
            (GEN7_IDR, [0, 0]) => Ok(StartupMessage::RequestIdr),
            (GEN7_START_B, [0]) => Ok(StartupMessage::StartB),
            (GEN7_IDR | GEN7_START_B, _) => Err(RecordError::Frame),
            (GEN7_INPUT, payload) => match parse_stock_input(payload) {
                Ok(event) => Ok(StartupMessage::Input(event)),
                Err(InputPacketError::Unsupported) => Ok(StartupMessage::Other),
                Err(InputPacketError::Frame) => Err(RecordError::Frame),
            },
            // Other authenticated records may be interleaved on different ENet
            // channels. Count their sequence without delivering their contents.
            _ => Ok(StartupMessage::Other),
        }
    }
}

/// One bitmap per launch: ENet ordering is per channel, not global.
/// The sequence never wraps within a key's lifetime.
#[derive(Default)]
struct ReplayWindow {
    high: Option<u32>,
    seen: u128,
}

impl ReplayWindow {
    fn contains_or_expired(&self, sequence: u32) -> bool {
        let Some(high) = self.high else { return false };
        if sequence > high { return false; }
        let distance = high - sequence;
        distance >= u128::BITS || (self.seen & (1 << distance)) != 0
    }

    fn mark(&mut self, sequence: u32) {
        match self.high {
            Some(high) if sequence <= high => self.seen |= 1 << (high - sequence),
            Some(high) => {
                self.seen = self.seen.checked_shl(sequence - high).unwrap_or(0) | 1;
                self.high = Some(sequence);
            }
            None => {
                self.high = Some(sequence);
                self.seen = 1;
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn stock_control_record(key: &[u8; 16], sequence: u32, opcode: u16, payload: &[u8]) -> Vec<u8> {
        let mut message = Vec::new();
        message.extend_from_slice(&opcode.to_le_bytes());
        message.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        message.extend_from_slice(payload);
        let mut iv = [0_u8; 12];
        for (index, byte) in iv[..4].iter_mut().enumerate() {
            *byte = (sequence >> (8 * index)) as u8;
        }
        iv[10] = b'C';
        iv[11] = b'C';
        let sealed = Aes128Gcm::new_from_slice(key).unwrap()
            .encrypt(Nonce::from_slice(&iv), message.as_slice()).unwrap();
        let tag_at = sealed.len() - 16;
        let mut wire = vec![1, 0];
        wire.extend_from_slice(&((sealed.len() + 4) as u16).to_le_bytes());
        wire.extend_from_slice(&sequence.to_le_bytes());
        wire.extend_from_slice(&sealed[tag_at..]);
        wire.extend_from_slice(&sealed[..tag_at]);
        wire
    }

    #[test]
    fn validates_stock_record_bytes_without_replay_or_unauthenticated_window_advance() {
        let key = [5; 16];
        let mut receiver = ControlReceiver::new(&key);
        let record = |seq, ty, payload: &[u8]| stock_control_record(&key, seq, ty, payload);
        assert_eq!(receiver.decode(&record(3, GEN7_IDR, &[0, 0])), Ok(StartupMessage::RequestIdr));
        assert_eq!(receiver.decode(&record(1, 0x0201, &[0x10])), Ok(StartupMessage::Other));
        assert_eq!(receiver.decode(&record(1, 0x0201, &[0x10])), Err(RecordError::Replay));
        let mut forgery = record(2000, GEN7_START_B, &[0]);
        forgery[8] ^= 1;
        assert_eq!(receiver.decode(&forgery), Err(RecordError::Authentication));
        assert_eq!(receiver.decode(&record(4, GEN7_START_B, &[0])), Ok(StartupMessage::StartB));
        assert_eq!(receiver.decode(&record(200, 0x0201, &[0x10])), Ok(StartupMessage::Other));
        assert_eq!(receiver.decode(&record(5, GEN7_START_B, &[0])), Err(RecordError::Replay));
        let mut bad_length = record(201, GEN7_START_B, &[0]);
        bad_length[2] ^= 1;
        assert_eq!(receiver.decode(&bad_length), Err(RecordError::Frame));
        assert_eq!(receiver.decode(&record(201, GEN7_IDR, &[1, 0])), Err(RecordError::Frame));
        assert_eq!(receiver.decode(&record(201, GEN7_START_B, &[0])), Err(RecordError::Replay));
        assert_eq!(receiver.decode(&record(u32::MAX, GEN7_START_B, &[0])), Ok(StartupMessage::StartB));
        assert_eq!(receiver.decode(&record(0, GEN7_START_B, &[0])), Err(RecordError::Replay));
    }
}
