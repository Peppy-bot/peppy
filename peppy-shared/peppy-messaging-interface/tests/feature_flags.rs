#[cfg(feature = "honez")]
#[test]
fn test_with_honez_feature() {
    use bytes::Bytes;
    use pmi::{
        Payload, PeppyMessagingInterfaceError, SubscriberBufferSizes, SubscriberQoS,
        HonezNetProtocol,
    };

    const { assert!(cfg!(feature = "honez"), "honez feature should be enabled") };

    let payload = Payload::from_bytes(Bytes::from_static(b"test payload"));
    assert_eq!(payload.len(), b"test payload".len());
    assert_eq!(payload.as_bytes().as_ref(), b"test payload");

    let qos = SubscriberQoS::Standard;
    assert_eq!(SubscriberBufferSizes::default().size_for(qos), 128);

    assert_eq!(HonezNetProtocol::default(), HonezNetProtocol::Tcp);

    let err = PeppyMessagingInterfaceError::UnsupportedEngine;
    assert_eq!(format!("{err}"), "UnsupportedEngine");

    let messenger_type = std::any::type_name::<pmi::Messenger>();
    assert!(
        messenger_type.ends_with("Messenger"),
        "Messenger type should be exported"
    );
}

#[cfg(not(feature = "honez"))]
#[test]
fn test_without_honez_feature() {
    use bytes::Bytes;
    use pmi::{Payload, PeppyMessagingInterfaceError, SubscriberBufferSizes, SubscriberQoS};

    assert!(
        !cfg!(feature = "honez"),
        "honez feature should be disabled for this test"
    );

    let payload = Payload::from_bytes(Bytes::from_static(b"test payload"));
    assert_eq!(payload.len(), b"test payload".len());
    assert_eq!(payload.as_bytes().as_ref(), b"test payload");

    let qos = SubscriberQoS::HighThroughput;
    assert_eq!(SubscriberBufferSizes::default().size_for(qos), 1024);

    let err = PeppyMessagingInterfaceError::UnsupportedEngine;
    assert_eq!(format!("{err}"), "UnsupportedEngine");

    let messenger_type = std::any::type_name::<pmi::Messenger>();
    assert!(
        messenger_type.ends_with("Messenger"),
        "Messenger type should be exported"
    );
}
