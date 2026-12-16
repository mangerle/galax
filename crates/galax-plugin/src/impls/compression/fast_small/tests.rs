use super::encoder::{DIST_BASE, SmallGzipScratch, compress_with_scratch, distance_slot};
use super::{SMALL_GZIP_MAX_LEN, compress_small_gzip};
use flate2::read::GzDecoder;
use proptest::prelude::*;
use std::io::Read;

fn gunzip(compressed: &[u8]) -> Vec<u8> {
    let mut dec = GzDecoder::new(compressed);
    let mut out = Vec::new();
    dec.read_to_end(&mut out).expect("Gzip 解压失败");
    out
}

#[test]
fn test_distance_slot_matches_rfc1951_table_for_all_small_distances() {
    for d in 1..=SMALL_GZIP_MAX_LEN {
        let mut expected = 0usize;
        while expected + 1 < 30 && (DIST_BASE[expected + 1] as usize) <= d {
            expected += 1;
        }
        assert_eq!(distance_slot(d), expected, "distance={} 映射错误", d);
    }
}

#[test]
fn test_small_gzip_edge_lengths_and_patterns() {
    let cases: Vec<Vec<u8>> = vec![
        vec![],
        vec![b'a'],
        vec![b'a', b'b'],
        vec![b'a', b'b', b'c'],
        vec![b'x'; 64],
        vec![b'x'; 256],
        vec![b'x'; 4096],
        (0..=255u8).cycle().take(1500).collect(),
        b"{\"id\":1,\"items\":[\"hello-world\",\"hello-world\",\"hello-world\"]}".to_vec(),
        (0..4096u32)
            .map(|i| ((i.wrapping_mul(1103515245).wrapping_add(12345)) >> 16) as u8)
            .collect(),
    ];

    for raw in cases {
        let gz = compress_small_gzip(&raw);
        assert!(gz.starts_with(&[0x1f, 0x8b]), "必须带 Gzip 魔数");
        assert_eq!(
            gunzip(&gz),
            raw,
            "解压结果必须与原始输入一致 (len={})",
            raw.len()
        );
    }
}

#[test]
fn test_epoch_wraparound_resets_safely_without_stale_matches() {
    let mut scratch = SmallGzipScratch::new();
    // 预先压入一批与后续无关的数据，并将 epoch 推至回绕边界
    let _ = compress_with_scratch(&mut scratch, b"stale-prefix-pattern-stale-prefix");
    scratch.epoch = u16::MAX;

    let target = b"wraparound-clean-payload-wraparound-clean-payload";
    let gz = compress_with_scratch(&mut scratch, target);
    assert_eq!(scratch.epoch, 1);
    assert_eq!(gunzip(&gz), target);

    // 回绕后紧接另一组全不同数据，验证哈希表已完整清空无陈旧误匹配
    let next_payload: Vec<u8> = (0..512u16).map(|i| (i % 251) as u8).collect();
    let gz2 = compress_with_scratch(&mut scratch, &next_payload);
    assert_eq!(gunzip(&gz2), next_payload);
}

proptest! {
    #[test]
    fn prop_small_gzip_roundtrip_arbitrary_bytes(data in proptest::collection::vec(any::<u8>(), 0..=SMALL_GZIP_MAX_LEN)) {
        let gz = compress_small_gzip(&data);
        prop_assert_eq!(gunzip(&gz), data);
    }
}

proptest! {
    #[test]
    fn prop_small_gzip_matches_flate2_reference(
        data in proptest::collection::vec(any::<u8>(), 0..=SMALL_GZIP_MAX_LEN)
    ) {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write;

        let fast = compress_small_gzip(&data);
        let mut reference = Vec::new();
        let mut encoder = GzEncoder::new(&mut reference, Compression::default());
        encoder.write_all(&data).expect("flate2 参考编码失败");
        encoder.finish().expect("flate2 参考编码收尾失败");

        // 差分护栏：两条编码路径产物均须被 flate2 解码回同一原始载荷，且 RFC 1952 尾部 CRC32+ISIZE 一致。
        prop_assert_eq!(gunzip(&fast), data.as_slice());
        prop_assert_eq!(gunzip(&reference), data.as_slice());
        prop_assert_eq!(&fast[fast.len() - 8..], &reference[reference.len() - 8..]);
    }
}
