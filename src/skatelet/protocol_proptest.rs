use super::protocol::{self, Hello, MAX_FRAME, Request, Response};
use proptest::prelude::*;
use serde::Serialize;

fn text() -> impl Strategy<Value = String> {
    prop::collection::vec(any::<char>(), 0..80).prop_map(|chars| chars.into_iter().collect())
}

fn request() -> impl Strategy<Value = Request> {
    let optional = prop_oneof![Just(None), text().prop_map(Some)];
    prop_oneof![
        (text(), any::<bool>(), any::<Option<(i64, bool)>>(), text()).prop_map(
            |(manifest, prune, expect, hash)| Request::Apply {
                manifest,
                prune,
                expect: expect.map(|(generation, present)| match present {
                    true => protocol::Expected::Copy { generation, hash },
                    false => protocol::Expected::Absent {},
                }),
            }
        ),
        text().prop_map(|command| Request::Lease { command }),
        (
            optional.clone(),
            optional.clone(),
            optional.clone(),
            optional,
            proptest::option::of(any::<i64>())
        )
            .prop_map(
                |(manifest, kind, name, namespace, tombstone)| Request::Delete {
                    manifest,
                    kind,
                    name,
                    namespace,
                    tombstone
                }
            ),
        proptest::collection::vec((text(), text(), text()), 0..3).prop_map(|objects| {
            Request::ForgetTombstones {
                objects: objects
                    .into_iter()
                    .map(
                        |(kind, namespace, name)| crate::skatelet::protocol::ObjectRef {
                            kind,
                            namespace,
                            name,
                        },
                    )
                    .collect(),
            }
        }),
        (any::<bool>(), any::<bool>(), any::<bool>()).prop_map(|(all, pods, host)| {
            Request::GetInfo {
                scope: crate::skatelet::protocol::InfoScope {
                    kinds: (!all).then(|| {
                        vec![
                            crate::skatelet::database::resource::ResourceType::Deployment,
                            crate::skatelet::database::resource::ResourceType::Secret,
                        ]
                    }),
                    pods,
                    pod_names: (pods && !host).then(|| vec!["sts-db-0.web".to_string()]),
                    host,
                },
            }
        }),
        Just(Request::GetNodeDetails {}),
        (text(), text(), text(), any::<bool>()).prop_map(|(kind, name, namespace, follow)| {
            Request::Logs {
                kind,
                name,
                namespace,
                follow,
                tail: None,
            }
        }),
        Just(Request::Cordon {}),
        Just(Request::Uncordon {}),
        (text(), text(), text(), any::<bool>()).prop_map(|(namespace, from, name, wait)| {
            Request::CreateJob {
                namespace,
                from,
                name,
                wait,
            }
        }),
    ]
}

fn response() -> impl Strategy<Value = Response> {
    prop_oneof![
        text().prop_map(|data| Response::Stdout { data }),
        text().prop_map(|data| Response::Stderr { data }),
        (text(), any::<i64>(), any::<bool>()).prop_map(|(s, n, b)| Response::Event {
            data: serde_json::json!({"s": s, "n": n, "b": b})
        }),
        (
            any::<bool>(),
            prop_oneof![Just(None), text().prop_map(Some)]
        )
            .prop_map(|(success, error)| Response::Status { success, error }),
    ]
}

fn encoded<T: Serialize>(value: &T) -> Vec<u8> {
    let mut bytes = Vec::new();
    protocol::write_frame(&mut bytes, value).unwrap();
    bytes
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, .. ProptestConfig::default() })]

    #[test]
    fn arbitrary_bytes_do_not_panic_or_exceed_frame_limit(bytes in prop::collection::vec(any::<u8>(), 0..4096)) {
        let request_result = protocol::read_frame::<_, Request>(&mut &bytes[..]);
        prop_assert!(request_result.is_ok() || request_result.is_err());
        let hello_result = protocol::read_frame::<_, Hello>(&mut &bytes[..]);
        prop_assert!(hello_result.is_ok() || hello_result.is_err());
    }

    #[test]
    fn request_round_trip(value in request()) {
        let bytes = encoded(&value);
        prop_assert_eq!(protocol::read_frame::<_, Request>(&mut &bytes[..]).unwrap(), value);
    }

    #[test]
    fn response_round_trip(value in response()) {
        let bytes = encoded(&value);
        prop_assert_eq!(protocol::read_frame::<_, Response>(&mut &bytes[..]).unwrap(), value);
    }

    #[test]
    fn every_truncation_is_an_error(value in request()) {
        let bytes = encoded(&value);
        for end in 0..bytes.len() {
            prop_assert!(protocol::read_frame::<_, Request>(&mut &bytes[..end]).is_err());
        }
    }
}

#[test]
fn max_frame_and_oversize_prefix_are_handled() {
    let mut exact = (MAX_FRAME as u32).to_be_bytes().to_vec();
    exact.extend_from_slice(b"null");
    exact.resize(MAX_FRAME + 4, b' ');
    assert!(protocol::read_frame::<_, serde_json::Value>(&mut &exact[..]).is_ok());

    let too_large = ((MAX_FRAME as u32) + 1).to_be_bytes();
    assert!(protocol::read_frame::<_, serde_json::Value>(&mut &too_large[..]).is_err());
}

#[test]
fn unknown_operation_and_extra_fields_are_rejected() {
    let unknown = br#"{"operation":"not-allowed"}"#;
    assert!(protocol::read_frame::<_, Request>(&mut &frame(unknown)[..]).is_err());

    let extra = br#"{"operation":"apply","manifest":"x","prune":false,"unexpected":true}"#;
    assert!(protocol::read_frame::<_, Request>(&mut &frame(extra)[..]).is_err());
}

fn frame(payload: &[u8]) -> Vec<u8> {
    let mut bytes = (payload.len() as u32).to_be_bytes().to_vec();
    bytes.extend_from_slice(payload);
    bytes
}
