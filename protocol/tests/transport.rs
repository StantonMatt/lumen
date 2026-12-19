use std::{
	io::ErrorKind,
	net::{IpAddr, Ipv4Addr, Ipv6Addr},
	time::Duration,
};

use lumen_protocol::{Identity, Listener, SERVER_NAME, connect, media, status};
use quinn::{ConnectionError, SendDatagramError, rustls::pki_types::PrivatePkcs8KeyDer};
use rcgen::{CertificateParams, KeyPair};
use tokio::time::timeout;

fn identity(key: &KeyPair, serial: u64) -> Identity {
	let mut params = CertificateParams::new(vec![SERVER_NAME.to_owned()]).unwrap();
	params.serial_number = Some(serial.into());
	Identity {
		certificate: params.self_signed(key).unwrap().into(),
		key: PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
	}
}

const V4: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const V6: IpAddr = IpAddr::V6(Ipv6Addr::LOCALHOST);

#[tokio::test]
async fn admission_media_and_revocation() {
	let host = identity(&KeyPair::generate().unwrap(), 1);
	let client = identity(&KeyPair::generate().unwrap(), 2);
	for ip in [V4, V6] {
		let listener = Listener::bind((ip, 0).into(), &host, ip, client.certificate.clone()).unwrap();
		let addr = listener.local_addr().unwrap();
		let dial = || connect(ip, &client, addr, &host.certificate);

		for (pairing, reason) in [(false, ErrorKind::ResourceBusy), (true, ErrorKind::WouldBlock)] {
			let (_, denied) = tokio::join!(async { listener.request().await.unwrap().busy(pairing) }, dial());
			assert_eq!(denied.unwrap_err().kind(), reason);
		}

		let (sender, receiver) = tokio::join!(
			async {
				let request = listener.request().await.unwrap();
				assert_eq!(request.peer_certificate(), &client.certificate);
				request.admit().await.unwrap()
			},
			dial()
		);
		let receiver = receiver.unwrap();
		let size = sender.max_datagram_size().unwrap();
		assert!(size < 1200);
		assert!(matches!(
			sender.send_datagram(vec![0; size + 1].into()),
			Err(SendDatagramError::TooLarge)
		));
		let payload = vec![42; size];
		sender.send_datagram_wait(payload.clone().into()).await.unwrap();
		let received = timeout(Duration::from_secs(2), receiver.read_datagram())
			.await
			.unwrap()
			.unwrap();
		assert_eq!(received, payload);
		assert_eq!(sender.stats().path.current_mtu, 1200);

		listener.revoke();
		let reason = timeout(Duration::from_secs(2), receiver.closed()).await.unwrap();
		assert!(matches!(reason, ConnectionError::ApplicationClosed(close) if close.reason == b"revoked"[..]));
	}
}

#[tokio::test]
async fn reject_untrusted_and_reissued_leaves_in_both_directions() {
	let server_key = KeyPair::generate().unwrap();
	let client_key = KeyPair::generate().unwrap();
	let host = identity(&server_key, 1);
	let client = identity(&client_key, 2);
	let stranger = identity(&KeyPair::generate().unwrap(), 3);
	let reissued_host = identity(&server_key, 4);
	let reissued_client = identity(&client_key, 5);
	let listener = Listener::bind((V4, 0).into(), &host, V4, client.certificate.clone()).unwrap();
	let addr = listener.local_addr().unwrap();
	for (offered, expected) in [
		(&stranger, &host),
		(&client, &stranger),
		(&client, &reissued_host),
		(&reissued_client, &host),
	] {
		let (request, session) = tokio::join!(
			async { listener.request().await?.admit().await },
			connect(V4, offered, addr, &expected.certificate)
		);
		assert!(request.is_err() && session.is_err());
	}
}

#[tokio::test]
async fn enforce_bind_and_source_addresses() {
	let host = identity(&KeyPair::generate().unwrap(), 1);
	let client = identity(&KeyPair::generate().unwrap(), 2);
	for ip in [
		IpAddr::V4(Ipv4Addr::UNSPECIFIED),
		IpAddr::V6(Ipv6Addr::UNSPECIFIED),
		"192.0.2.1".parse().unwrap(),
	] {
		let result = Listener::bind((ip, 0).into(), &host, ip, client.certificate.clone());
		assert!(matches!(result, Err(e) if e.kind() == ErrorKind::PermissionDenied));
	}
	let other = "127.0.0.2".parse().unwrap();
	let listener = Listener::bind((V4, 0).into(), &host, other, client.certificate.clone()).unwrap();
	let addr = listener.local_addr().unwrap();
	tokio::select! {
		result = listener.request() => assert!(matches!(result, Err(e) if e.kind() == ErrorKind::PermissionDenied)),
		result = connect(V4, &client, addr, &host.certificate) => panic!("unexpected result: {result:?}"),
	}
}

#[tokio::test]
async fn status_reports_activity_only_to_the_paired_mac_without_disturbing_its_session() {
	let host = identity(&KeyPair::generate().unwrap(), 1);
	let client = identity(&KeyPair::generate().unwrap(), 2);
	let stranger = identity(&KeyPair::generate().unwrap(), 3);
	let listener = Listener::bind((V4, 0).into(), &host, V4, client.certificate.clone()).unwrap();
	let addr = listener.local_addr().unwrap();
	let check = |who| status(V4, who, addr, &host.certificate);
	let (session, receiver) = tokio::join!(
		async { listener.request().await.unwrap().admit().await.unwrap() },
		connect(V4, &client, addr, &host.certificate)
	);
	let receiver = receiver.unwrap();
	for (busy, expected) in [
		(None, None),
		(Some(false), Some(ErrorKind::ResourceBusy)),
		(Some(true), Some(ErrorKind::WouldBlock)),
	] {
		let host = async {
			let request = listener.request().await.unwrap();
			assert!(request.is_status());
			request.answer(busy);
		};
		let ((), answer) = tokio::join!(host, check(&client));
		assert_eq!(answer.err().map(|e| e.kind()), expected);
	}
	// An older desktop drops the unknown request after authenticating this Mac.
	let ((), answer) = tokio::join!(async { drop(listener.request().await.unwrap()) }, check(&client));
	assert_eq!(answer.unwrap_err().kind(), ErrorKind::Unsupported);
	let (request, answer) = tokio::join!(listener.request(), check(&stranger));
	assert!(request.is_err() && answer.is_err());
	session.send_datagram_wait(vec![7].into()).await.unwrap();
	assert_eq!(receiver.read_datagram().await.unwrap(), vec![7]);
	media::display(&session, 2560, 1440, 0).await.unwrap();
	let (mut media, ..) = media::Receiver::start(&receiver).await.unwrap();
	// No denominator or a truncated report must not turn into a green sample.
	media::report_quality(&session, 0, 0).await;
	session
		.send_datagram_wait(vec![media::QUALITY, 0].into())
		.await
		.unwrap();
	media::report_quality(&session, 250, 3).await;
	assert!(matches!(
		timeout(Duration::from_secs(1), media.next()).await.unwrap().unwrap(),
		media::Event::Quality { loss_per_mille: 12, .. }
	));
	assert!(session.close_reason().is_none() && receiver.close_reason().is_none());
}
