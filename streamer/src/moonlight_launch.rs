//! Validates launch-provided Moonlight session keys and creates per-session ciphers.
//! The caller must authenticate the GameStream launch request before using this module.
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::{
    crypto::{CryptoError, MoonlightVideoCipher},
    moonlight_control_v2::ControlReceiver,
    moonlight_rtsp_crypto::{MoonlightRtspCipher, RtspCryptoError},
    moonlight_sdp::MoonlightStreamProfile,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchCryptoError {
    InvalidKeyEncoding,
    InvalidKeyLength(usize),
    Rtsp(RtspCryptoError),
    Video(CryptoError),
}
impl std::fmt::Display for LaunchCryptoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidKeyEncoding => f.write_str("Moonlight rikey must contain only hexadecimal digits"),
            Self::InvalidKeyLength(n) => write!(f, "Moonlight rikey decoded to {n} bytes; expected 16"),
            Self::Rtsp(error) => write!(f, "cannot initialize encrypted RTSP: {error}"),
            Self::Video(error) => write!(f, "cannot initialize encrypted video: {error}"),
        }
    }
}
impl std::error::Error for LaunchCryptoError {}

/// Parsed per-launch Moonlight key. Secret bytes are cleared when dropped.
pub struct MoonlightLaunchCrypto {
    key: Zeroizing<[u8; 16]>,
}
impl MoonlightLaunchCrypto {
    /// Parse the 32-hex-character `rikey` launch parameter.
    pub fn from_rikey_hex(encoded: &str) -> Result<Self, LaunchCryptoError> {
        if encoded.len() % 2 != 0 || !encoded.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(LaunchCryptoError::InvalidKeyEncoding);
        }
        if encoded.len() != 32 {
            return Err(LaunchCryptoError::InvalidKeyLength(encoded.len() / 2));
        }
        let mut key = Zeroizing::new([0; 16]);
        for (output, pair) in key.iter_mut().zip(encoded.as_bytes().chunks_exact(2)) {
            *output = (hex_nibble(pair[0]).ok_or(LaunchCryptoError::InvalidKeyEncoding)? << 4)
                | hex_nibble(pair[1]).ok_or(LaunchCryptoError::InvalidKeyEncoding)?;
        }
        Ok(Self { key })
    }

    pub(crate) fn fingerprint(&self) -> [u8; 32] {
        Sha256::digest(self.key.as_ref()).into()
    }

    pub(crate) fn control_receiver(&self) -> ControlReceiver {
        ControlReceiver::new(&self.key)
    }

    /// Create only the ciphers enabled by launch negotiation, each scoped to this key.
    /// Follow the encryption flags negotiated in the client's ANNOUNCE SDP.
    pub fn establish_for_profile(
        self,
        encrypted_rtsp: bool,
        profile: &MoonlightStreamProfile,
    ) -> Result<NegotiatedMoonlightCiphers, LaunchCryptoError> {
        self.establish(encrypted_rtsp, profile.video_encryption_enabled())
    }

    pub fn establish(
        self,
        encrypted_rtsp: bool,
        encrypted_video: bool,
    ) -> Result<NegotiatedMoonlightCiphers, LaunchCryptoError> {
        let rtsp = encrypted_rtsp.then(|| MoonlightRtspCipher::new(self.key.as_ref()))
            .transpose().map_err(LaunchCryptoError::Rtsp)?;
        let video = encrypted_video.then(|| MoonlightVideoCipher::new(self.key.as_ref(), 0))
            .transpose().map_err(LaunchCryptoError::Video)?;
        Ok(NegotiatedMoonlightCiphers { rtsp, video })
    }
}
fn hex_nibble(value: u8) -> Option<u8> {
    match value {
        b'0'..=b'9' => Some(value - b'0'),
        b'a'..=b'f' => Some(value - b'a' + 10),
        b'A'..=b'F' => Some(value - b'A' + 10),
        _ => None,
    }
}
pub struct NegotiatedMoonlightCiphers {
    pub rtsp: Option<MoonlightRtspCipher>,
    pub video: Option<MoonlightVideoCipher>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_launch_key_and_obeys_encryption_negotiation() {
        let launch = MoonlightLaunchCrypto::from_rikey_hex("00112233445566778899aAbBcCdDeEfF").unwrap();
        let plain = launch.establish(false, false).unwrap();
        assert!(plain.rtsp.is_none());
        assert!(plain.video.is_none());
        let encrypted = MoonlightLaunchCrypto::from_rikey_hex("00112233445566778899aAbBcCdDeEfF")
            .unwrap().establish(true, true).unwrap();
        assert!(encrypted.rtsp.is_some());
        assert!(encrypted.video.is_some());
    }

    #[test]
    fn rejects_malformed_and_wrong_length_keys() {
        assert_eq!(MoonlightLaunchCrypto::from_rikey_hex("xyz").err(), Some(LaunchCryptoError::InvalidKeyEncoding));
        assert_eq!(MoonlightLaunchCrypto::from_rikey_hex("001").err(), Some(LaunchCryptoError::InvalidKeyEncoding));
        assert_eq!(MoonlightLaunchCrypto::from_rikey_hex("0011").err(), Some(LaunchCryptoError::InvalidKeyLength(2)));
        assert_eq!(MoonlightLaunchCrypto::from_rikey_hex("").err(), Some(LaunchCryptoError::InvalidKeyLength(0)));
    }

    #[test]
    fn profile_encryption_bit_selects_video_cipher_without_enabling_control_encryption() {
        let mut profile = MoonlightStreamProfile {
            width: 1280, height: 720, frames_per_second: 60, bitrate_kbps: 12000,
            packet_size: 1200, codec: crate::moonlight_sdp::VideoCodec::H264,
            minimum_fec_packets: 0, moonlight_feature_flags: 0, nvidia_feature_flags: 0,
            encryption_flags: 0,
        };
        let key = "00112233445566778899aabbccddeeff";
        let clear_video = MoonlightLaunchCrypto::from_rikey_hex(key).unwrap()
            .establish_for_profile(true, &profile).unwrap();
        assert!(clear_video.rtsp.is_some());
        assert!(clear_video.video.is_none());

        profile.encryption_flags = crate::moonlight_sdp::SS_ENC_VIDEO;
        let encrypted_video = MoonlightLaunchCrypto::from_rikey_hex(key).unwrap()
            .establish_for_profile(false, &profile).unwrap();
        assert!(encrypted_video.rtsp.is_none());
        assert!(encrypted_video.video.is_some());
    }

    #[test]
    fn different_launch_keys_produce_different_video_ciphertexts() {
        let first = MoonlightLaunchCrypto::from_rikey_hex(&"11".repeat(16)).unwrap();
        let second = MoonlightLaunchCrypto::from_rikey_hex(&"22".repeat(16)).unwrap();
        let mut first_video = first.establish(false, true).unwrap().video.unwrap();
        let mut second_video = second.establish(false, true).unwrap().video.unwrap();
        let a = first_video.seal_shard(1, b"payload").unwrap();
        let b = second_video.seal_shard(1, b"payload").unwrap();
        assert_ne!(&a[16..32], &b[16..32]);
    }
}
