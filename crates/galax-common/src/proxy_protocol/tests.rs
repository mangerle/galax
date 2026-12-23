use std::net::SocketAddr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

use super::v2::{V2_CMD_LOCAL, V2_CMD_PROXY, V2_FAM_TCP4, V2_FAM_UNSPEC};
use super::*;

#[test]
fn v1_ipv4_ipv6_and_unknown_roundtrip() {
    let src4: SocketAddr = "203.0.113.10:51234".parse().unwrap();
    let dst4: SocketAddr = "10.0.0.2:443".parse().unwrap();
    let mut raw = encode_v1(src4, dst4).unwrap();
    let tail = b"\x16\x03\x01client-hello";
    raw.extend_from_slice(tail);
    let parsed = parse_proxy_protocol(&raw).unwrap();
    let ParseStatus::Complete(parsed) = parsed else {
        panic!("预期完整解析");
    };
    assert_eq!(
        parsed.header,
        ProxyProtocolHeader::Proxied {
            src: src4,
            dst: dst4
        }
    );
    assert_eq!(&raw[parsed.consumed..], tail);

    let src6: SocketAddr = "[2001:db8::10]:45678".parse().unwrap();
    let dst6: SocketAddr = "[2001:db8::1]:8443".parse().unwrap();
    let raw6 = encode_v1(src6, dst6).unwrap();
    assert_eq!(
        parse_proxy_protocol(&raw6).unwrap(),
        ParseStatus::Complete(ParsedProxyProtocol {
            header: ProxyProtocolHeader::Proxied {
                src: src6,
                dst: dst6
            },
            consumed: raw6.len(),
        })
    );

    let unknown = b"PROXY UNKNOWN\r\nGET / HTTP/1.1\r\n";
    let ParseStatus::Complete(parsed_u) = parse_proxy_protocol(unknown).unwrap() else {
        panic!("预期解析 UNKNOWN");
    };
    assert_eq!(parsed_u.header, ProxyProtocolHeader::Local);
    assert_eq!(&unknown[parsed_u.consumed..], b"GET / HTTP/1.1\r\n");
}

#[test]
fn v2_ipv4_ipv6_tlv_and_local_roundtrip() {
    let src4: SocketAddr = "198.51.100.7:12345".parse().unwrap();
    let dst4: SocketAddr = "10.1.0.8:443".parse().unwrap();
    let mut raw = encode_v2(src4, dst4);
    // 追加合法 TLV（例如 AWS VPC Endpoint ID 类型 0xEA，长度 4）
    let tlv_val = b"vpce";
    raw[14..16].copy_from_slice(&((12 + 3 + tlv_val.len()) as u16).to_be_bytes());
    raw.push(0xEA);
    raw.extend_from_slice(&(tlv_val.len() as u16).to_be_bytes());
    raw.extend_from_slice(tlv_val);
    let tail = b"NEXT_TLS_BYTES";
    raw.extend_from_slice(tail);

    let ParseStatus::Complete(parsed) = parse_proxy_protocol(&raw).unwrap() else {
        panic!("预期完整解析 v2");
    };
    assert_eq!(
        parsed.header,
        ProxyProtocolHeader::Proxied {
            src: src4,
            dst: dst4
        }
    );
    assert_eq!(&raw[parsed.consumed..], tail);

    // LOCAL 健康检查命令
    let mut local = Vec::from(*V2_SIGNATURE);
    local.extend_from_slice(&[V2_CMD_LOCAL, V2_FAM_UNSPEC, 0x00, 0x00]);
    assert_eq!(
        parse_proxy_protocol(&local).unwrap(),
        ParseStatus::Complete(ParsedProxyProtocol {
            header: ProxyProtocolHeader::Local,
            consumed: V2_HEADER_LEN,
        })
    );
}

#[test]
fn rejects_invalid_signature_oversized_tlv_and_bad_tlv() {
    assert_eq!(
        parse_proxy_protocol(b"GET / HTTP/1.1\r\n"),
        Err(ProxyProtocolError::InvalidSignature)
    );

    // 超大 TLV 长度（> V2_MAX_PAYLOAD_LEN）
    let mut oversized = Vec::from(*V2_SIGNATURE);
    oversized.extend_from_slice(&[V2_CMD_PROXY, V2_FAM_TCP4]);
    oversized.extend_from_slice(&((V2_MAX_PAYLOAD_LEN + 1) as u16).to_be_bytes());
    assert_eq!(
        parse_proxy_protocol(&oversized),
        Err(ProxyProtocolError::V2PayloadTooLarge {
            len: V2_MAX_PAYLOAD_LEN + 1,
            max_len: V2_MAX_PAYLOAD_LEN,
        })
    );

    // 截断 TLV
    let src4: SocketAddr = "1.2.3.4:1000".parse().unwrap();
    let dst4: SocketAddr = "5.6.7.8:443".parse().unwrap();
    let mut bad_tlv = encode_v2(src4, dst4);
    bad_tlv[14..16].copy_from_slice(&16u16.to_be_bytes());
    bad_tlv.extend_from_slice(&[0x01, 0x00, 0x05, b'a']);
    assert!(matches!(
        parse_proxy_protocol(&bad_tlv),
        Err(ProxyProtocolError::InvalidV2Tlv { .. })
    ));

    // v1 超长无换行
    let long_v1 = format!("PROXY TCP4 {}", "1".repeat(V1_MAX_LEN));
    assert_eq!(
        parse_proxy_protocol(long_v1.as_bytes()),
        Err(ProxyProtocolError::V1TooLong {
            max_len: V1_MAX_LEN,
        })
    );
}

#[tokio::test]
async fn exact_stream_reader_preserves_sticky_tls_payload_and_times_out() {
    let src: SocketAddr = "203.0.113.88:44444".parse().unwrap();
    let dst: SocketAddr = "10.0.0.1:8443".parse().unwrap();
    let payload = b"\x16\x03\x01\x00\x05hello";

    // v1 粘包测试
    let (mut client, mut server) = duplex(1024);
    let mut packet = encode_v1(src, dst).unwrap();
    packet.extend_from_slice(payload);
    client.write_all(&packet).await.unwrap();
    let header = read_proxy_protocol_exact(&mut server, Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(header, ProxyProtocolHeader::Proxied { src, dst });
    let mut rest = vec![0u8; payload.len()];
    server.read_exact(&mut rest).await.unwrap();
    assert_eq!(&rest, payload);

    // v2 粘包测试
    let (mut client2, mut server2) = duplex(1024);
    let mut packet2 = encode_v2(src, dst);
    packet2.extend_from_slice(payload);
    client2.write_all(&packet2).await.unwrap();
    let header2 = read_proxy_protocol_exact(&mut server2, Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(header2, ProxyProtocolHeader::Proxied { src, dst });
    let mut rest2 = vec![0u8; payload.len()];
    server2.read_exact(&mut rest2).await.unwrap();
    assert_eq!(&rest2, payload);

    // 慢速半包超时测试
    let (mut client3, mut server3) = duplex(1024);
    client3.write_all(&V2_SIGNATURE[..6]).await.unwrap();
    let err = read_proxy_protocol_exact(&mut server3, Duration::from_millis(50))
        .await
        .unwrap_err();
    assert!(matches!(err, ProxyProtocolError::Timeout { .. }));
}
