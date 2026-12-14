#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use ductkit_relay_proto::AgentId;
use ductkit_relay_proto::frame::{
    Frame, Hello, HelloError, MAX_FRAME_LEN, RefuseReason, Role, read_frame, write_frame,
};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

fn agent(n: u8) -> AgentId {
    AgentId(format!("agt_{:032x}", n))
}

fn json_of(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap()
}

#[tokio::test]
async fn a_frame_is_a_big_endian_length_then_the_body() {
    let mut out = Vec::new();
    write_frame(&mut out, b"{}").await.unwrap();
    assert_eq!(out, [0, 0, 0, 2, b'{', b'}']);
    let mut reader = &out[..];
    assert_eq!(read_frame(&mut reader).await.unwrap(), b"{}");
}

#[tokio::test]
async fn frames_round_trip_through_a_stream() {
    let (mut a, mut b) = tokio::io::duplex(64);
    let writer = tokio::spawn(async move {
        for i in 0..3u8 {
            write_frame(&mut a, &vec![i; 1000]).await.unwrap();
        }
    });
    for i in 0..3u8 {
        assert_eq!(read_frame(&mut b).await.unwrap(), vec![i; 1000]);
    }
    writer.await.unwrap();
}

#[tokio::test]
async fn a_body_of_exactly_1_mib_is_accepted() {
    let body = vec![b' '; MAX_FRAME_LEN];
    let mut out = Vec::new();
    write_frame(&mut out, &body).await.unwrap();
    let mut reader = &out[..];
    assert_eq!(read_frame(&mut reader).await.unwrap().len(), MAX_FRAME_LEN);
}

#[tokio::test]
async fn a_frame_over_1_mib_is_refused() {
    let mut out = Vec::new();
    let error = write_frame(&mut out, &vec![b' '; MAX_FRAME_LEN + 1])
        .await
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    assert!(out.is_empty());

    let len = (MAX_FRAME_LEN as u32 + 1).to_be_bytes();
    let mut reader = &len[..];
    let error = read_frame(&mut reader).await.unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
}

#[tokio::test]
async fn a_truncated_frame_is_unexpected_eof() {
    let mut reader: &[u8] = &[0, 0, 0, 5, b'{'];
    let error = read_frame(&mut reader).await.unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
    let mut reader: &[u8] = &[0, 0];
    let error = read_frame(&mut reader).await.unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
}

#[tokio::test]
async fn read_frame_reads_from_a_slowly_written_stream() {
    let (mut a, mut b) = tokio::io::duplex(1);
    let writer = tokio::spawn(async move {
        a.write_all(&[0, 0, 0, 3]).await.unwrap();
        a.write_all(b"abc").await.unwrap();
    });
    assert_eq!(read_frame(&mut b).await.unwrap(), b"abc");
    writer.await.unwrap();
}

#[test]
fn hello_has_the_exact_json() {
    let hello = Hello {
        role: Role::Agent,
        token_id: "0123456789abcdef".into(),
        auth_key: "ab".repeat(32),
    };
    assert_eq!(
        json_of(&hello.encode()),
        json!({ "v": 1, "role": "agent", "token_id": "0123456789abcdef", "auth_key": "ab".repeat(32) })
    );
    assert_eq!(Hello::decode(&hello.encode()).unwrap(), hello);

    let engine = Hello {
        role: Role::Engine,
        ..hello
    };
    assert_eq!(json_of(&engine.encode())["role"], "engine");
    assert_eq!(Hello::decode(&engine.encode()).unwrap(), engine);
}

#[test]
fn hello_with_another_version_is_bad_version() {
    for body in [
        json!({ "v": 2, "role": "agent", "token_id": "t", "auth_key": "k" }),
        json!({ "v": 0, "role": "agent", "token_id": "t", "auth_key": "k" }),
        json!({ "v": "1", "role": "agent", "token_id": "t", "auth_key": "k" }),
        json!({ "role": "agent", "token_id": "t", "auth_key": "k" }),
        json!({ "v": 2, "something": "new" }),
    ] {
        let body = serde_json::to_vec(&body).unwrap();
        assert!(
            matches!(Hello::decode(&body), Err(HelloError::BadVersion)),
            "{}",
            String::from_utf8_lossy(&body)
        );
    }
}

#[test]
fn hello_that_is_not_correct_is_malformed() {
    for body in [
        b"not json".to_vec(),
        b"[1]".to_vec(),
        serde_json::to_vec(&json!({ "v": 1, "role": "agent", "token_id": "t" })).unwrap(),
        serde_json::to_vec(&json!({ "v": 1, "role": "robot", "token_id": "t", "auth_key": "k" }))
            .unwrap(),
    ] {
        assert!(
            matches!(Hello::decode(&body), Err(HelloError::Malformed(_))),
            "{}",
            String::from_utf8_lossy(&body)
        );
    }
}

#[test]
fn hello_ignores_unknown_fields() {
    let body = serde_json::to_vec(&json!({
        "v": 1, "role": "engine", "token_id": "t", "auth_key": "k", "later": { "x": 1 }
    }))
    .unwrap();
    let hello = Hello::decode(&body).unwrap();
    assert_eq!(hello.role, Role::Engine);
    assert_eq!(hello.token_id, "t");
}

#[test]
fn each_frame_has_the_exact_json_and_round_trips() {
    let cases = [
        (
            Frame::Welcome {
                agent_id: Some(agent(1)),
            },
            json!({ "v": 1, "type": "welcome", "agent_id": agent(1).0 }),
        ),
        (
            Frame::Welcome { agent_id: None },
            json!({ "v": 1, "type": "welcome" }),
        ),
        (
            Frame::Refused {
                reason: RefuseReason::BadToken,
            },
            json!({ "v": 1, "type": "refused", "reason": "bad_token" }),
        ),
        (
            Frame::Refused {
                reason: RefuseReason::BadVersion,
            },
            json!({ "v": 1, "type": "refused", "reason": "bad_version" }),
        ),
        (
            Frame::Refused {
                reason: RefuseReason::Unavailable,
            },
            json!({ "v": 1, "type": "refused", "reason": "unavailable" }),
        ),
        (
            Frame::Refused {
                reason: RefuseReason::NotConnected,
            },
            json!({ "v": 1, "type": "refused", "reason": "not_connected" }),
        ),
        (
            Frame::Agents {
                agents: vec![agent(1), agent(2)],
            },
            json!({ "v": 1, "type": "agents", "agents": [agent(1).0, agent(2).0] }),
        ),
        (
            Frame::Agents { agents: vec![] },
            json!({ "v": 1, "type": "agents", "agents": [] }),
        ),
        (
            Frame::Open { agent_id: agent(3) },
            json!({ "v": 1, "type": "open", "agent_id": agent(3).0 }),
        ),
        (Frame::Ok, json!({ "v": 1, "type": "ok" })),
    ];
    for (frame, expected) in cases {
        let body = frame.encode();
        assert_eq!(json_of(&body), expected);
        assert_eq!(Frame::decode(&body).unwrap(), frame);
    }
}

#[test]
fn frames_ignore_unknown_fields() {
    let body = br#"{ "v": 1, "type": "welcome", "agent_id": "agt_1", "region": "eu" }"#;
    assert_eq!(
        Frame::decode(body).unwrap(),
        Frame::Welcome {
            agent_id: Some(AgentId("agt_1".into()))
        }
    );
    let body = br#"{ "v": 1, "type": "ok", "extra": [1, 2] }"#;
    assert_eq!(Frame::decode(body).unwrap(), Frame::Ok);
}

#[test]
fn an_unknown_type_decodes_to_unknown() {
    let body = br#"{ "v": 1, "type": "drain", "deadline": 30 }"#;
    assert_eq!(Frame::decode(body).unwrap(), Frame::Unknown);
    let body = br#"{ "v": 1, "type": "unknown" }"#;
    assert_eq!(Frame::decode(body).unwrap(), Frame::Unknown);
}

#[test]
fn an_unknown_refuse_reason_decodes_to_other() {
    let body = br#"{ "v": 1, "type": "refused", "reason": "too_busy" }"#;
    assert_eq!(
        Frame::decode(body).unwrap(),
        Frame::Refused {
            reason: RefuseReason::Other
        }
    );
}

#[test]
fn a_frame_with_no_type_or_wrong_fields_is_an_error() {
    assert!(Frame::decode(br#"{ "v": 1 }"#).is_err());
    assert!(Frame::decode(br#"{ "v": 1, "type": "open" }"#).is_err());
    assert!(Frame::decode(br#"{ "v": 1, "type": "agents", "agents": "x" }"#).is_err());
    assert!(Frame::decode(b"not json").is_err());
}

#[test]
fn the_debug_output_of_a_hello_hides_the_auth_key() {
    let key = ductkit_relay_proto::Token::generate()
        .agent_auth_key()
        .to_hex();
    let hello = Hello {
        role: Role::Agent,
        token_id: "0123456789abcdef".into(),
        auth_key: key.clone(),
    };
    for text in [format!("{hello:?}"), format!("{hello:#?}")] {
        assert!(!text.contains(&key[..8]), "{text}");
        assert!(text.contains("0123456789abcdef"), "{text}");
    }
}
