use std::fmt;
use std::fs::File;
use std::io::{BufReader, ErrorKind};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use rcgen::{
	BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, KeyPair, KeyUsagePurpose, SerialNumber,
};
use rsa::rand_core::RngCore;
use rsa::{
	RsaPrivateKey,
	pkcs8::{EncodePrivateKey, LineEnding},
};

use rustls::client::danger::HandshakeSignatureValid;
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, Error, ServerConfig, SignatureScheme};
use sha2::{Digest, Sha256};
use tokio::net::TcpStream;
use tokio_rustls::{TlsAcceptor as TlsAcceptorTokio, server::TlsStream};
use tracing::Level;
use x509_parser::prelude::*;

use aws_lc_rs::signature::{
	RSA_PKCS1_2048_8192_SHA256, RSA_PKCS1_2048_8192_SHA384, RSA_PKCS1_2048_8192_SHA512, RSA_PSS_2048_8192_SHA256,
	RSA_PSS_2048_8192_SHA384, RSA_PSS_2048_8192_SHA512, UnparsedPublicKey,
};

/// A lenient client certificate verifier that mirrors Sunshine's validation behavior.
///
/// This verifier accepts X.509 v1, v2, and v3 certificates, ignoring:
/// - Certificate version (accepts v1/v2/v3, not just v3)
/// - Expiration (accepts expired and not-yet-valid certificates)
/// - Issuer validation (skips chain validation)
///
/// Cryptographic signature verification is still performed during the TLS handshake
/// using the verifier's configured signature algorithms and manual signature checks.
///
/// Actual authorization (checking if the certificate belongs to a paired client)
/// happens at the application layer via fingerprint matching.
struct LenientClientCertVerifier {
	supported_algs: WebPkiSupportedAlgorithms,
}

impl LenientClientCertVerifier {
	fn new() -> Self {
		let provider = CryptoProvider::get_default()
			.cloned()
			.unwrap_or_else(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()));
		Self {
			supported_algs: provider.signature_verification_algorithms,
		}
	}

	/// Perform lenient certificate validation, mirroring Sunshine's openssl_verify_cb().
	///
	/// This function:
	/// - Accepts X.509 v1, v2, and v3 certificates
	/// - Ignores expiration errors (expired, not-yet-valid)
	/// - Ignores issuer validation errors
	/// - Logs certificate metadata for debugging (only when DEBUG level is enabled)
	///
	/// To avoid redundant parsing overhead, certificate parsing only occurs when
	/// debug logging is enabled. The certificate is still validated for basic
	/// DER encoding correctness in all cases.
	fn lenient_validate(&self, cert_der: &[u8]) -> Result<(), Error> {
		if tracing::level_enabled!(Level::DEBUG) {
			let (_, cert) = X509Certificate::from_der(cert_der).map_err(|e| {
				tracing::debug!("Failed to parse client certificate: {}", e);
				Error::InvalidCertificate(rustls::CertificateError::BadEncoding)
			})?;

			let version = cert.version();
			let subject = cert.subject().to_string();
			let fingerprint = Sha256::digest(cert_der);

			tracing::debug!(
				"Accepted client certificate: version={}, subject={}, fingerprint={}",
				version,
				subject,
				hex::encode(fingerprint)
			);
		}

		Ok(())
	}

	/// Verify a signature manually using aws-lc-rs, bypassing WebPki's X.509 v2 rejection.
	fn verify_signature_manual(
		&self,
		message: &[u8],
		cert_der: &[u8],
		dss: &DigitallySignedStruct,
		tls13: bool,
	) -> Result<HandshakeSignatureValid, Error> {
		let (_, cert) = X509Certificate::from_der(cert_der).map_err(|e| {
			tracing::debug!("Failed to parse certificate for public key extraction: {e}");
			Error::InvalidCertificate(rustls::CertificateError::BadEncoding)
		})?;
		let alg: &dyn aws_lc_rs::signature::VerificationAlgorithm = match dss.scheme {
			SignatureScheme::RSA_PKCS1_SHA256 => &RSA_PKCS1_2048_8192_SHA256,
			SignatureScheme::RSA_PKCS1_SHA384 => &RSA_PKCS1_2048_8192_SHA384,
			SignatureScheme::RSA_PKCS1_SHA512 => &RSA_PKCS1_2048_8192_SHA512,
			SignatureScheme::RSA_PSS_SHA256 => &RSA_PSS_2048_8192_SHA256,
			SignatureScheme::RSA_PSS_SHA384 => &RSA_PSS_2048_8192_SHA384,
			SignatureScheme::RSA_PSS_SHA512 => &RSA_PSS_2048_8192_SHA512,
			SignatureScheme::ECDSA_NISTP256_SHA256 => &aws_lc_rs::signature::ECDSA_P256_SHA256_ASN1,
			SignatureScheme::ECDSA_NISTP384_SHA384 => &aws_lc_rs::signature::ECDSA_P384_SHA384_ASN1,
			SignatureScheme::ED25519 => &aws_lc_rs::signature::ED25519,
			scheme => {
				let version = if tls13 { "TLS 1.3" } else { "TLS 1.2" };
				tracing::warn!("Unsupported signature scheme for {version}: {scheme:?}");
				return Err(Error::InvalidCertificate(
					rustls::CertificateError::UnsupportedSignatureAlgorithmContext {
						signature_algorithm_id: vec![],
						supported_algorithms: vec![],
					},
				));
			},
		};
		UnparsedPublicKey::new(alg, &*cert.public_key().subject_public_key.data)
			.verify(message, dss.signature())
			.map(|_| HandshakeSignatureValid::assertion())
			.map_err(|e| {
				tracing::warn!("{:?} signature verification failed: {e:?}", dss.scheme);
				Error::InvalidCertificate(rustls::CertificateError::BadSignature)
			})
	}
}

impl fmt::Debug for LenientClientCertVerifier {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("LenientClientCertVerifier").finish()
	}
}

impl ClientCertVerifier for LenientClientCertVerifier {
	fn offer_client_auth(&self) -> bool {
		true
	}

	fn client_auth_mandatory(&self) -> bool {
		false
	}

	fn root_hint_subjects(&self) -> &[rustls::DistinguishedName] {
		&[]
	}

	fn verify_client_cert(
		&self,
		end_entity: &CertificateDer<'_>,
		_intermediates: &[CertificateDer<'_>],
		_now: UnixTime,
	) -> Result<ClientCertVerified, Error> {
		self.lenient_validate(end_entity.as_ref())?;
		Ok(ClientCertVerified::assertion())
	}

	fn verify_tls12_signature(
		&self,
		message: &[u8],
		cert: &CertificateDer<'_>,
		dss: &DigitallySignedStruct,
	) -> Result<HandshakeSignatureValid, Error> {
		self.verify_signature_manual(message, cert.as_ref(), dss, false)
	}

	fn verify_tls13_signature(
		&self,
		message: &[u8],
		cert: &CertificateDer<'_>,
		dss: &DigitallySignedStruct,
	) -> Result<HandshakeSignatureValid, Error> {
		self.verify_signature_manual(message, cert.as_ref(), dss, true)
	}

	fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
		self.supported_algs.supported_schemes()
	}
}

pub(crate) struct TlsAcceptor {
	acceptor: TlsAcceptorTokio,
}

impl TlsAcceptor {
	pub(crate) fn from_config<P: AsRef<Path>>(certificate: P, private_key: P) -> Result<Self, ()> {
		let config = load_tls_files(certificate, private_key)?;
		let acceptor = TlsAcceptorTokio::from(Arc::new(config));
		Ok(Self { acceptor })
	}

	pub(crate) async fn accept(&self, connection: TcpStream) -> Result<TlsStream<TcpStream>, ()> {
		match self.acceptor.accept(connection).await {
			Ok(stream) => Ok(stream),
			Err(e) if e.kind() == ErrorKind::UnexpectedEof => {
				tracing::debug!("TLS handshake aborted by peer: {}", e);
				Err(())
			},
			Err(e) => {
				tracing::warn!("TLS handshake failed: {}", e);
				Err(())
			},
		}
	}
}

fn load_tls_files<P: AsRef<Path>>(certificate: P, private_key: P) -> Result<ServerConfig, ()> {
	let certs = load_certs(certificate.as_ref())?;
	let key = load_private_key(private_key.as_ref())?;

	let config = ServerConfig::builder()
		.with_client_cert_verifier(Arc::new(LenientClientCertVerifier::new()))
		.with_single_cert(certs, key)
		.map_err(|e| tracing::error!("Failed to create TLS configuration: {}", e))?;

	Ok(config)
}

/// Write a file that only the user can read.
fn load_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>, ()> {
	let mut reader =
		BufReader::new(File::open(path).map_err(|e| tracing::error!("Failed to open certificate file: {}", e))?);
	rustls_pemfile::certs(&mut reader)
		.collect::<Result<Vec<_>, _>>()
		.map_err(|e| tracing::error!("Failed to load certificate: {}", e))
}

fn load_private_key(path: &Path) -> Result<PrivateKeyDer<'static>, ()> {
	let mut reader =
		BufReader::new(File::open(path).map_err(|e| tracing::error!("Failed to open private key file: {}", e))?);
	rustls_pemfile::private_key(&mut reader)
		.map_err(|e| tracing::error!("Failed to load private key: {}", e))?
		.ok_or_else(|| tracing::error!("No private key found in file"))
}

/// Generate a self-signed TLS certificate and private key.
///
/// Creates a 2048-bit RSA key pair and a self-signed X.509 certificate valid for
/// 10 years. The certificate includes the following properties:
/// - Common Name: "lumen"
/// - CA constraint: unconstrained (can sign other certificates)
/// - Key usages: digital signature, key encipherment, key agreement
/// - Serial number: random 64-bit value
pub(crate) fn create_certificate() -> Result<(String, String), Box<dyn std::error::Error>> {
	// rsa depends on rand_core 0.6, so we use its bundled OsRng
	let mut rng = rsa::rand_core::OsRng;
	let private_key = RsaPrivateKey::new(&mut rng, 2048)?;
	let key_pem = private_key.to_pkcs8_pem(LineEnding::LF)?.to_string();

	let mut params = CertificateParams::default();
	params.not_before = SystemTime::now().into();
	params.not_after = (SystemTime::now() + Duration::from_secs(3650 * 24 * 60 * 60)).into();
	params.serial_number = Some(SerialNumber::from(rng.next_u64()));

	let mut distinguished_name = DistinguishedName::new();
	distinguished_name.push(DnType::CommonName, "lumen");
	params.distinguished_name = distinguished_name;

	params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
	params.key_usages = vec![
		KeyUsagePurpose::DigitalSignature,
		KeyUsagePurpose::KeyEncipherment,
		KeyUsagePurpose::KeyAgreement,
	];

	let key_pair = KeyPair::from_pem(&key_pem)?;
	let cert = params.self_signed(&key_pair)?;

	Ok((cert.pem(), key_pem))
}

/// Load the TLS certificate and private key, or create and save new ones if the certificate is
/// missing (it is written last, so no client can have paired with a half-written pair).
pub fn load_or_create_certificate(cert_path: &Path, key_path: &Path) -> Result<(String, String), ()> {
	if !cert_path.exists() {
		tracing::info!("No certificate found, creating a new one.");
		let (cert, pkey) = create_certificate().map_err(|e| tracing::error!("Failed to create certificate: {e}"))?;
		// The key first: a certificate without its key would stop every later start.
		for (path, contents) in [(key_path, &pkey), (cert_path, &cert)] {
			crate::state::write_private(path, contents.as_bytes())
				.map_err(|e| tracing::error!("Failed to write {}: {e}", path.display()))?;
		}
		Ok((cert, pkey))
	} else {
		let cert = std::fs::read_to_string(cert_path)
			.map_err(|e| tracing::error!("Failed to read server certificate: {e}"))?;
		let pkey = std::fs::read_to_string(key_path).map_err(|e| tracing::error!("Failed to read private key: {e}"))?;
		Ok((cert, pkey))
	}
}
