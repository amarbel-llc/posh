//! Added by posh (posh#286): Noise IK over P-384, end to end through the
//! public API, as posh uses it.
#![cfg(feature = "std")]
#![cfg(all(
    feature = "p384",
    feature = "use-aes-gcm",
    feature = "use-sha2",
    feature = "use-getrandom"
))]

use snow::{
    Builder,
    params::{DHChoice, NoiseParams},
};

type TestResult = Result<(), Box<dyn core::error::Error>>;

const IK_P384: &str = "Noise_IK_P384_AESGCM_SHA512";

#[test]
fn p384_protocol_name_parses() -> TestResult {
    let params: NoiseParams = IK_P384.parse()?;
    assert_eq!(params.dh, DHChoice::P384, "the DH named P384");
    Ok(())
}

#[test]
fn p384_keypair_is_48_byte_scalar_and_x_coordinate() -> TestResult {
    let keypair = Builder::new(IK_P384.parse()?).generate_keypair()?;
    assert_eq!(keypair.private.len(), 48, "private scalar length");
    assert_eq!(keypair.public.len(), 48, "public x-coordinate length");
    Ok(())
}

#[test]
fn ik_handshake_over_p384_completes_and_carries_data() -> TestResult {
    let params: NoiseParams = IK_P384.parse()?;
    let client = Builder::new(params.clone()).generate_keypair()?;
    let host = Builder::new(params.clone()).generate_keypair()?;

    let mut initiator = Builder::new(params.clone())
        .local_private_key(&client.private)?
        .remote_public_key(&host.public)?
        .build_initiator()?;
    let mut responder = Builder::new(params).local_private_key(&host.private)?.build_responder()?;

    let mut msg = [0_u8; 1024];
    let mut out = [0_u8; 1024];

    let len = initiator.write_message(b"msg1 payload", &mut msg)?;
    // e (48) + encrypted s (48 + 16) + encrypted payload (12 + 16).
    assert_eq!(len, 48 + 64 + 28, "msg1 length");
    let read = responder.read_message(&msg[..len], &mut out)?;
    assert_eq!(&out[..read], b"msg1 payload", "msg1 payload");
    assert_eq!(
        responder.get_remote_static(),
        Some(&client.public[..]),
        "the host learns the client's static key"
    );

    let len = responder.write_message(b"msg2 payload", &mut msg)?;
    let read = initiator.read_message(&msg[..len], &mut out)?;
    assert_eq!(&out[..read], b"msg2 payload", "msg2 payload");

    let mut initiator_transport = initiator.into_transport_mode()?;
    let mut responder_transport = responder.into_transport_mode()?;
    let len = initiator_transport.write_message(b"hack the planet", &mut msg)?;
    let read = responder_transport.read_message(&msg[..len], &mut out)?;
    assert_eq!(&out[..read], b"hack the planet", "transport message");
    Ok(())
}

#[test]
fn ik_msg1_with_an_invalid_ephemeral_key_is_refused() -> TestResult {
    let params: NoiseParams = IK_P384.parse()?;
    let client = Builder::new(params.clone()).generate_keypair()?;
    let host = Builder::new(params.clone()).generate_keypair()?;

    let mut initiator = Builder::new(params.clone())
        .local_private_key(&client.private)?
        .remote_public_key(&host.public)?
        .build_initiator()?;
    let mut responder = Builder::new(params).local_private_key(&host.private)?.build_responder()?;

    let mut msg = [0_u8; 1024];
    let mut out = [0_u8; 1024];
    let len = initiator.write_message(b"", &mut msg)?;
    // Replace the ephemeral key (the first 48 bytes) with an x above the field prime.
    msg[..48].fill(0xff);
    assert!(
        responder.read_message(&msg[..len], &mut out).is_err(),
        "a msg1 with an invalid ephemeral key was accepted"
    );
    Ok(())
}

#[test]
fn ik_initiator_refuses_an_invalid_host_static_key() -> TestResult {
    let params: NoiseParams = IK_P384.parse()?;
    let client = Builder::new(params.clone()).generate_keypair()?;
    let bad_host = [0xff_u8; 48];
    let mut initiator = Builder::new(params)
        .local_private_key(&client.private)?
        .remote_public_key(&bad_host)?
        .build_initiator()?;
    let mut msg = [0_u8; 1024];
    assert!(
        initiator.write_message(b"", &mut msg).is_err(),
        "msg1 was written to an invalid host key"
    );
    Ok(())
}
