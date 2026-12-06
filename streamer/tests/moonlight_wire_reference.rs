//! Independent stock-client framing checks plus C NanoRS differential coverage.
use std::{io::Write, path::Path, process::{Command, Stdio}};
use aphelion_streamer::moonlight_video::{MoonlightVideoConfig, MoonlightVideoPacketizer};

fn wire_metadata(packet: &[u8]) -> (usize, usize, usize, usize) {
    let info = u32::from_le_bytes(packet[28..32].try_into().unwrap());
    ((packet[27] >> 4 & 3) as usize, (info >> 22) as usize,
     (info >> 4 & 255) as usize, (info >> 12 & 1023) as usize)
}

fn invoke(reference: &Path, mode: &str, data: usize, parity: usize, size: usize, input: Vec<u8>) -> Vec<u8> {
    let mut child = Command::new(reference).arg(mode).args([data.to_string(), parity.to_string(), size.to_string()])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    // Write concurrently so larger parity blocks do not deadlock over pipe capacity.
    let mut stdin = child.stdin.take().unwrap();
    let writer = std::thread::spawn(move || stdin.write_all(&input).unwrap());
    let result = child.wait_with_output().unwrap();
    writer.join().unwrap();
    assert!(result.status.success(), "pinned NanoRS {mode} failed");
    result.stdout
}

#[test]
fn stock_client_frame_and_block_numbers_cross_rtp_wrap_without_losing_packet_index() {
    let profile = aphelion_streamer::moonlight_sdp::MoonlightStreamProfile {
        width: 1920, height: 1080, frames_per_second: 60, bitrate_kbps: 20_000,
        packet_size: 1024, codec: aphelion_streamer::moonlight_sdp::VideoCodec::H264,
        minimum_fec_packets: 0, moonlight_feature_flags: 0, nvidia_feature_flags: 0, encryption_flags: 0,
    };
    let config = MoonlightVideoConfig { initial_sequence: 65534, fec_percentage: 20, ..Default::default() }
        .apply_session_profile(&profile, true).unwrap();
    let mut packetizer = MoonlightVideoPacketizer::new(config).unwrap();
    let nal = [&[0x65][..], &vec![0x7e; 1024 * 229]].concat();
    let packets = packetizer.packetize(1, 1500, true, 13, &[&nal], None).unwrap();
    assert!(packets.iter().all(|p| p.len() == 1024 + 16 && p[0] == 0x90));
    assert_eq!(&packets[0][20..24], &1_u32.to_le_bytes());
    assert_eq!(&packets[0][32..36], &[1, 13, 0, 2]);
    let mut block_count = 0;
    for block in packets.chunk_by(|a, b| wire_metadata(a).0 == wire_metadata(b).0) {
        let (index, data, percentage, _) = wire_metadata(&block[0]);
        assert_eq!(index, block_count);
        assert_eq!(block.len(), data + (data * percentage).div_ceil(100));
        assert_eq!(block[0][27] >> 6, 1);
        assert_eq!(block[0][24] & 4, 4);
        assert_eq!(block[data-1][24] & 2, 2);
        for (offset, shard) in block[..data].iter().enumerate() {
            let spi = u32::from_le_bytes(shard[16..20].try_into().unwrap()) >> 8;
            assert_eq!(spi as u16, u16::from_be_bytes(shard[2..4].try_into().unwrap()));
            if offset != 0 {
                let prev = u32::from_le_bytes(block[offset-1][16..20].try_into().unwrap()) >> 8;
                assert_eq!(spi, prev + 1);
            }
        }
        block_count += 1;
    }
    assert_eq!(block_count, 2);
    assert_eq!(&packets[2][2..4], &0_u16.to_be_bytes());
    assert_eq!(u32::from_le_bytes(packets[2][16..20].try_into().unwrap()) >> 8, 65536);
}

#[test]
fn differential_encode_and_single_loss_repair_with_pinned_moonlight_nanors() {
    let Some(reference) = std::env::var_os("APHELION_NANORS_REFERENCE") else {
        // The dedicated hosted step sets and requires the C oracle. The ordinary
        // Rust suite can run without the pinned upstream submodules.
        return;
    };
    for (payload, minimum, percent) in [(9, 1, 0), (19, 2, 20), (130, 2, 20), (13000, 1, 20)] {
        let mut nal: Vec<u8> = (0..payload).map(|i| (i*67+101) as u8).collect();
        nal[0] = 0x65;
        let mut packetizer = MoonlightVideoPacketizer::new(MoonlightVideoConfig {
            shard_size: 64, initial_sequence: 65533, fec_percentage: percent,
            minimum_fec_packets: minimum, multi_fec_supported: true, ..Default::default()
        }).unwrap();
        let packets = packetizer.packetize(1, 777, true, 1, &[&nal], None).unwrap();
        for block in packets.chunk_by(|a, b| wire_metadata(a).0 == wire_metadata(b).0) {
            let (_, data, percentage, _) = wire_metadata(&block[0]);
            let parity = block.len() - data;
            assert_eq!(parity, (data * percentage).div_ceil(100));
            let mut original = block[..data].concat();
            for shard in original.chunks_exact_mut(64) {
                // The reference host fills RTP and fecInfo after parity. The
                // receiver rewrites the finalized RTP/index fields on recovery.
                shard[..16].fill(0);
                shard[28..32].fill(0);
            }
            let comparison = invoke(Path::new(&reference), "encode", data, parity, 64, original);
            for (actual, expected) in block[data..].iter().zip(comparison.chunks_exact(64)) {
                assert_eq!(&actual[16..20], &expected[16..20], "protected stream packet index");
                assert_eq!(&actual[24..27], &expected[24..27], "protected video flags");
                assert_eq!(&actual[32..], &expected[32..], "Cauchy video payload parity");
            }
            let repaired = invoke(Path::new(&reference), "repair-first", data, parity, 64, block.concat());
            assert_eq!(&repaired[16..20], &block[0][16..20]);
            assert_eq!(&repaired[24..27], &block[0][24..27]);
            assert_eq!(&repaired[32..], &block[0][32..], "stock NanoRS recovered exact payload");
        }
    }
}
