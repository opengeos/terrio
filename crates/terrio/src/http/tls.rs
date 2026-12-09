// SPDX-FileCopyrightText: Copyright (c) 2019 Martin Algesten
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Adapted from ureq 3.5.1, src/tls/rustls.rs (connector and transport adapter).
// https://github.com/algesten/ureq/blob/33ca9d35e97b6a10e767fb0fa3139f01d315e89c/src/tls/rustls.rs

//! Additional roots without losing Mozilla-applied trust-anchor constraints.

use std::fmt;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::{Arc, OnceLock};

use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::time::{Duration, Instant};
use ureq::unversioned::transport::{
    Buffers, ConnectProxyConnector, ConnectionDetails, Connector, LazyBuffers, NextTimeout, RustlsConnector, TcpConnector, Transport,
    TransportAdapter,
};

use super::Http10CloseConnector;

/// The TLS cryptography of every native client, or why this build has none on this CPU.
pub(super) type Provider = Result<Arc<CryptoProvider>, String>;

/// The CPU features `rustls-graviola` needs, as `std::arch` names them. graviola 0.4 asserts
/// `aes`, `pclmulqdq`, `bmi1`, `adx`, `avx` and `avx2` at each of its entry points (a panic at the
/// first handshake, not when the provider is made). Its README also requires `ssse3` and `bmi2`,
/// which its assembly uses (`mulx`) without checking.
#[cfg(target_arch = "x86_64")]
const GRAVIOLA_CPU_FEATURES: [&str; 8] = ["aes", "pclmulqdq", "ssse3", "avx", "avx2", "adx", "bmi1", "bmi2"];
/// The CPU features `rustls-graviola` asserts on AArch64.
#[cfg(target_arch = "aarch64")]
const GRAVIOLA_CPU_FEATURES: [&str; 4] = ["neon", "aes", "pmull", "sha2"];

/// Whether this CPU has `feature`, one of [`GRAVIOLA_CPU_FEATURES`].
#[cfg(target_arch = "x86_64")]
fn cpu_has(feature: &str) -> bool {
    match feature {
        "aes" => std::arch::is_x86_feature_detected!("aes"),
        "pclmulqdq" => std::arch::is_x86_feature_detected!("pclmulqdq"),
        "ssse3" => std::arch::is_x86_feature_detected!("ssse3"),
        "avx" => std::arch::is_x86_feature_detected!("avx"),
        "avx2" => std::arch::is_x86_feature_detected!("avx2"),
        "adx" => std::arch::is_x86_feature_detected!("adx"),
        "bmi1" => std::arch::is_x86_feature_detected!("bmi1"),
        "bmi2" => std::arch::is_x86_feature_detected!("bmi2"),
        _ => false,
    }
}

/// Whether this CPU has `feature`, one of [`GRAVIOLA_CPU_FEATURES`].
#[cfg(target_arch = "aarch64")]
fn cpu_has(feature: &str) -> bool {
    match feature {
        "neon" => std::arch::is_aarch64_feature_detected!("neon"),
        "aes" => std::arch::is_aarch64_feature_detected!("aes"),
        "pmull" => std::arch::is_aarch64_feature_detected!("pmull"),
        "sha2" => std::arch::is_aarch64_feature_detected!("sha2"),
        _ => false,
    }
}

/// The features graviola needs that `has` reports missing, in [`GRAVIOLA_CPU_FEATURES`] order.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn graviola_missing(has: impl Fn(&str) -> bool) -> Vec<&'static str> {
    GRAVIOLA_CPU_FEATURES.into_iter().filter(|feature| !has(feature)).collect()
}

/// graviola when no feature it needs is missing, otherwise the fallback when the build has one.
/// Without one, the missing features, so that HTTPS fails naming them instead of panicking.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn select<T>(
    missing: Vec<&'static str>,
    graviola: impl FnOnce() -> T,
    fallback: Option<impl FnOnce() -> T>,
) -> Result<T, Vec<&'static str>> {
    match (missing.is_empty(), fallback) {
        (true, _) => Ok(graviola()),
        (false, Some(fallback)) => Ok(fallback()),
        (false, None) => Err(missing),
    }
}

/// Why HTTPS is unavailable on a CPU that lacks `missing`.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn unsupported_cpu(missing: &[&str]) -> String {
    let architecture = if cfg!(target_arch = "x86_64") { "x86-64" } else { "AArch64" };
    format!(
        "HTTPS is unavailable on this CPU: its TLS cryptography (rustls-graviola) needs the {architecture} features {}, \
         and this CPU lacks {}. Plain HTTP works; terrio built with the `ring-fallback` feature (which needs a C compiler) \
         uses ring here instead",
        GRAVIOLA_CPU_FEATURES.join(", "),
        missing.join(", ")
    )
}

/// graviola where the CPU has what it needs; elsewhere ring, when the build has it.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn detect_provider() -> Provider {
    // rustls 0.23.48 deprecated `ring::default_provider` for lacking post-quantum key exchange;
    // keep it for the opt-in `ring-fallback` path on CPUs that lack graviola's required ISA.
    #[cfg(feature = "ring-fallback")]
    #[allow(deprecated)]
    let fallback = Some(rustls::crypto::ring::default_provider);
    #[cfg(not(feature = "ring-fallback"))]
    let fallback = None::<fn() -> CryptoProvider>;
    select(graviola_missing(cpu_has), rustls_graviola::default_provider, fallback)
        .map(Arc::new)
        .map_err(|missing| unsupported_cpu(&missing))
}

/// ring, on the architectures graviola does not support.
// rustls 0.23.48 deprecated `ring::default_provider` ("no support for post-quantum algorithms");
// keep it here for non-x86_64/aarch64 targets where graviola is unavailable.
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
#[allow(deprecated)]
fn detect_provider() -> Provider {
    Ok(Arc::new(rustls::crypto::ring::default_provider()))
}

/// The same crypto provider for the ordinary and additional-CA clients, without global state.
/// The CPU is checked once per process.
pub(super) fn crypto_provider() -> Provider {
    static PROVIDER: OnceLock<Provider> = OnceLock::new();
    PROVIDER.get_or_init(detect_provider).clone()
}

/// Fails each HTTPS connection with why there is no TLS cryptography, before it is opened; plain
/// HTTP connections go on. `None` lets every connection through.
#[derive(Debug)]
pub(super) struct TlsUnavailable(pub(super) Option<String>);

impl Connector<()> for TlsUnavailable {
    type Out = ();

    fn connect(&self, details: &ConnectionDetails, chained: Option<()>) -> Result<Option<()>, ureq::Error> {
        match &self.0 {
            Some(reason) if details.needs_tls() => {
                Err(ureq::Error::Other(Box::new(io::Error::new(io::ErrorKind::Unsupported, reason.clone()))))
            }
            _ => Ok(chained),
        }
    }
}

/// What terrio's TLS accepts, for the hints of [`legacy_hint`].
const SUPPORTED: &str = "terrio's TLS (rustls) supports only TLS 1.3, and TLS 1.2 with ECDHE key exchange and AES-GCM \
     or ChaCha20-Poly1305 cipher suites, whatever the settings";

/// What to do about a server terrio's TLS cannot talk to, for the hints of [`legacy_hint`].
const REMEDY: &str = "Ask the server's operator to enable TLS 1.2 or 1.3 with modern cipher suites, or read it through \
     a TLS-terminating proxy on a trusted network, or with a terrio built with the `gdal` feature (`GDAL:` prefix), whose \
     curl and OpenSSL can be configured for legacy servers";

/// The DER of the signature algorithm OIDs that SHA-1 or MD5 certificate signatures name:
/// `sha1WithRSAEncryption` (1.2.840.113549.1.1.5), `md5WithRSAEncryption` (1.2.840.113549.1.1.4)
/// and `ecdsa-with-SHA1` (1.2.840.10045.4.1).
const WEAK_SIGNATURE_OIDS: [(&[u8], &str); 3] = [
    (&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x05], "SHA-1"),
    (&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x04], "MD5"),
    (&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x01], "SHA-1"),
];

/// The digest a certificate's signature algorithm identifier names, when it is SHA-1 or MD5.
fn weak_digest(algorithm: &[u8]) -> Option<&'static str> {
    WEAK_SIGNATURE_OIDS.iter().find(|(oid, _)| algorithm.windows(oid.len()).any(|window| window == *oid)).map(|(_, digest)| *digest)
}

/// Why a TLS handshake with a legacy server failed, and what to do, for an error message: the
/// failures of servers that OpenSSL 3 reaches only at a lowered security level (RSA keys shorter
/// than 2048 bits at `SECLEVEL=1`; TLS 1.0 and 1.1 and SHA-1 signatures at `SECLEVEL=0`) or
/// with cipher suites rustls does not implement (CBC, static RSA, finite-field DHE), which rustls
/// refuses at any setting. `None` for other TLS errors. Written from the
/// handshakes of rustls 0.23.46 with OpenSSL 4.1 `s_server` configured as such servers.
pub(super) fn legacy_hint(error: &rustls::Error) -> Option<String> {
    use rustls::{AlertDescription, CertificateError, PeerIncompatible};
    let hint = match error {
        rustls::Error::AlertReceived(AlertDescription::ProtocolVersion)
        | rustls::Error::PeerIncompatible(
            PeerIncompatible::ServerDoesNotSupportTls12Or13 | PeerIncompatible::ServerTlsVersionIsDisabledByOurConfig,
        ) => format!(
            "the server refused TLS 1.2 and 1.3, so it likely offers only TLS 1.0 or 1.1 (which OpenSSL 3 allows only at \
             SECLEVEL=0); {SUPPORTED}. {REMEDY}"
        ),
        rustls::Error::AlertReceived(AlertDescription::HandshakeFailure | AlertDescription::InsufficientSecurity)
        | rustls::Error::PeerIncompatible(
            PeerIncompatible::NoCipherSuitesInCommon | PeerIncompatible::NoKxGroupsInCommon | PeerIncompatible::NoSignatureSchemesInCommon,
        ) => format!(
            "the server shares no cipher suite, key exchange or signature algorithm with terrio; {SUPPORTED}. A server \
             that requires CBC, static RSA or finite-field DHE cipher suites, or SHA-1 handshake signatures (which \
             OpenSSL 3 allows only at SECLEVEL=0), cannot be reached. {REMEDY}"
        ),
        rustls::Error::InvalidCertificate(CertificateError::UnsupportedSignatureAlgorithmContext { signature_algorithm_id, .. }) => {
            let digest = weak_digest(signature_algorithm_id)?;
            format!(
                "a certificate of the server's chain is signed with {digest}, which terrio refuses, as OpenSSL 3 does from \
                 SECLEVEL=1. Ask the server's operator for a SHA-256 certificate, or read it through a TLS-terminating \
                 proxy on a trusted network. As a last resort, TERRIO_HTTP_UNSAFESSL=YES (GDAL_HTTP_UNSAFESSL) reads it \
                 without verifying any certificate chain or hostname, which lets anyone on the network impersonate the \
                 server"
            )
        }
        rustls::Error::InvalidCertificate(CertificateError::BadSignature) => format!(
            "a signature of the server did not verify. The likely cause is an RSA key shorter than 2048 bits (which \
             OpenSSL accepts at SECLEVEL=1), which terrio refuses at any setting, TERRIO_HTTP_UNSAFESSL included; a \
             misconfigured server or a tampered connection fails this way too. {REMEDY}"
        ),
        _ => return None,
    };
    Some(hint)
}

/// Keep default anchors byte-for-byte, including constraints applied outside the DER.
/// Explicit duplicate public roots cannot remove those constraints either.
fn augmented_roots(certificates: impl IntoIterator<Item = CertificateDer<'static>>) -> Result<RootCertStore, String> {
    let defaults = webpki_roots::TLS_SERVER_ROOTS;
    let mut roots = RootCertStore { roots: defaults.to_vec() };
    for certificate in certificates {
        let mut extra = RootCertStore::empty();
        extra.add(certificate).map_err(|_| "TERRIO_HTTP_CAINFO: invalid CA certificate in PEM bundle".to_string())?;
        for anchor in extra.roots {
            if !defaults
                .iter()
                .any(|known| known.subject == anchor.subject && known.subject_public_key_info == anchor.subject_public_key_info)
            {
                roots.roots.push(anchor);
            }
        }
    }
    Ok(roots)
}

fn read_bundle(path: &Path) -> Result<RootCertStore, String> {
    if !path.is_absolute() {
        return Err("TERRIO_HTTP_CAINFO: PEM CA bundle path must be absolute".into());
    }
    // Avoid the adapter's dataset-not-found mapping for a missing configuration file.
    let pem = std::fs::read(path).map_err(|error| format!("TERRIO_HTTP_CAINFO: cannot read PEM CA bundle ({:?})", error.kind()))?;
    let mut certificates = Vec::new();
    for item in ureq::tls::parse_pem(&pem) {
        match item {
            Ok(ureq::tls::PemItem::Certificate(cert)) => certificates.push(CertificateDer::from(cert.der().to_vec())),
            Ok(_) => {}
            Err(_) => return Err("TERRIO_HTTP_CAINFO: invalid PEM CA bundle".into()),
        }
    }
    if certificates.is_empty() {
        return Err("TERRIO_HTTP_CAINFO: PEM CA bundle contains no certificates".into());
    }
    augmented_roots(certificates)
}

/// ureq's DER-only RootCerts::Specific cannot represent Mozilla's applied constraints.
/// Use its public proxy/TCP adapters with a rustls verifier built from complete anchors.
/// Without TLS cryptography (`provider` is an error), HTTPS fails with its reason, as it does with
/// a bundle that cannot be read.
pub(super) fn with_bundle(config: ureq::config::Config, path: &Path, provider: Provider) -> ureq::Agent {
    let configured = provider.and_then(|provider| read_bundle(path).map(|roots| (provider, roots))).and_then(|(provider, roots)| {
        ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map(|builder| builder.with_root_certificates(roots).with_no_client_auth())
            .map_err(|_| "TERRIO_HTTP_CAINFO: cannot configure TLS protocol versions".into())
    });
    let (tls, error) = match configured {
        Ok(mut tls) => {
            tls.enable_sni = config.tls_config().use_sni();
            (Some(Arc::new(tls)), None)
        }
        Err(error) => (None, Some(error)),
    };
    agent_with_tls(config, tls, error)
}

/// A client that does not verify the server's certificate or match its name, for
/// `TERRIO_HTTP_UNSAFESSL=YES` (`GDAL_HTTP_UNSAFESSL`, which GDAL 3.13.3 turns into curl's
/// `CURLOPT_SSL_VERIFYPEER=0` and `CURLOPT_SSL_VERIFYHOST=0`). It takes precedence over a CA
/// bundle, as in GDAL. Without TLS cryptography (`provider` is an error), HTTPS fails with its
/// reason, as with a bundle that cannot be read.
pub(super) fn without_verification(config: ureq::config::Config, provider: Provider) -> ureq::Agent {
    let configured = provider.and_then(|provider| {
        ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map(|builder| builder.dangerous().with_custom_certificate_verifier(Arc::new(NoVerify { provider })).with_no_client_auth())
            .map_err(|_| "TERRIO_HTTP_UNSAFESSL: cannot configure TLS protocol versions".into())
    });
    let (tls, error) = match configured {
        Ok(mut tls) => {
            tls.enable_sni = config.tls_config().use_sni();
            (Some(Arc::new(tls)), None)
        }
        Err(error) => (None, Some(error)),
    };
    agent_with_tls(config, tls, error)
}

/// Skips certificate-chain and hostname verification while validating handshake signatures.
/// `NoVerify` is only installed by [`without_verification`], for `TERRIO_HTTP_UNSAFESSL=YES`.
#[derive(Debug)]
struct NoVerify {
    provider: Arc<CryptoProvider>,
}

impl rustls::client::danger::ServerCertVerifier for NoVerify {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    // Handshake signatures are still verified against the certificate's key, as curl's
    // VERIFYPEER=0 does; only chain and name validation are skipped.
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

/// An agent whose TLS connections use `tls` (a custom `ClientConfig`), failing HTTPS with `error`
/// when there is none. Same proxy-before-TCP ordering as DefaultConnector; this workspace does not
/// enable ureq's SOCKS feature, so it is refused here rather than silently going direct.
fn agent_with_tls(config: ureq::config::Config, tls: Option<Arc<ClientConfig>>, error: Option<String>) -> ureq::Agent {
    let connector = BundleGuard(error)
        .chain(ConnectProxyConnector::default())
        .chain(TcpConnector::default())
        .chain(HandshakeWatch)
        .chain(CustomTlsConnector(tls))
        .chain(Http10CloseConnector);
    ureq::Agent::with_parts(config, connector, DefaultResolver::default())
}

/// The agent of the default TLS configuration: ureq's `DefaultConnector` (a CONNECT proxy, TCP,
/// then rustls with the compiled Mozilla roots), with [`HandshakeWatch`] between TCP and TLS.
/// HTTPS fails with `unavailable` when there is no TLS cryptography.
pub(super) fn with_default_roots(config: ureq::config::Config, unavailable: Option<String>) -> ureq::Agent {
    let connector = TlsUnavailable(unavailable)
        .chain(ConnectProxyConnector::default())
        .chain(TcpConnector::default())
        .chain(HandshakeWatch)
        .chain(RustlsConnector::default())
        .chain(Http10CloseConnector);
    ureq::Agent::with_parts(config, connector, DefaultResolver::default())
}

/// An HTTPS connection that the server closed or reset before sending a single byte, during the
/// TLS handshake. Servers that offer only CBC cipher suites answer rustls' ClientHello this way
/// (observed: `gis.police.pl` and `uslugi.wrotamazowsza.pl` reset or close it, offering only
/// `ECDHE-RSA-AES256-SHA384`); so do firewalls and overloaded servers, so it stays a transient
/// error. The I/O error it wraps is its source.
#[derive(Debug)]
pub(super) struct HandshakeInterrupted(io::Error);

impl fmt::Display for HandshakeInterrupted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the server closed the connection during the TLS handshake without answering ({})", self.0)
    }
}

impl std::error::Error for HandshakeInterrupted {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

/// What to do about a [`HandshakeInterrupted`] connection, for its error message.
pub(super) fn interrupted_hint() -> String {
    format!(
        "servers that offer only CBC cipher suites have been seen to close the connection this way, as can a \
         firewall or an overloaded server; {SUPPORTED}. {REMEDY}"
    )
}

/// Marks the I/O failures of an HTTPS connection that has received nothing yet as
/// [`HandshakeInterrupted`], placed between TCP and TLS. Plain HTTP connections pass through.
#[derive(Debug)]
struct HandshakeWatch;

impl<In: Transport> Connector<In> for HandshakeWatch {
    type Out = Box<dyn Transport>;

    fn connect(&self, details: &ConnectionDetails, chained: Option<In>) -> Result<Option<Self::Out>, ureq::Error> {
        Ok(chained.map(|transport| {
            if details.needs_tls() && !transport.is_tls() {
                Box::new(Watched { inner: transport.boxed(), received: false }) as Box<dyn Transport>
            } else {
                transport.boxed()
            }
        }))
    }
}

/// A TCP connection under TLS that has `received` its first bytes or not (see [`HandshakeWatch`]).
#[derive(Debug)]
struct Watched {
    inner: Box<dyn Transport>,
    received: bool,
}

impl Watched {
    /// `error` marked as [`HandshakeInterrupted`] while nothing was received, as it is otherwise.
    fn mark(&self, error: ureq::Error) -> ureq::Error {
        match error {
            ureq::Error::Io(io) if !self.received && interrupted_kind(io.kind()) => {
                ureq::Error::Io(io::Error::new(io.kind(), HandshakeInterrupted(io)))
            }
            other => other,
        }
    }
}

/// Whether an I/O error of this kind means that the peer closed or reset the connection.
fn interrupted_kind(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted | io::ErrorKind::BrokenPipe | io::ErrorKind::UnexpectedEof
    )
}

impl Transport for Watched {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.inner.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        self.inner.transmit_output(amount, timeout).map_err(|error| self.mark(error))
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        match self.inner.await_input(timeout) {
            Ok(true) => {
                self.received = true;
                Ok(true)
            }
            // The end of the stream before the server said anything: rustls would report it as
            // an unexpected end of file.
            Ok(false) if !self.received => Err(self.mark(io::Error::new(io::ErrorKind::UnexpectedEof, "end of stream").into())),
            Ok(false) => Ok(false),
            Err(error) => Err(self.mark(error)),
        }
    }

    fn is_open(&mut self) -> bool {
        self.inner.is_open()
    }

    fn is_tls(&self) -> bool {
        self.inner.is_tls()
    }
}

#[derive(Debug)]
struct BundleGuard(Option<String>);

impl Connector<()> for BundleGuard {
    type Out = ();

    fn connect(&self, details: &ConnectionDetails, chained: Option<()>) -> Result<Option<()>, ureq::Error> {
        if details.needs_tls()
            && let Some(error) = &self.0
        {
            return Err(ureq::Error::Other(Box::new(io::Error::new(io::ErrorKind::InvalidInput, error.clone()))));
        }
        if let Some(proxy) = details.config.proxy()
            && !proxy.is_no_proxy(details.uri)
            && !matches!(proxy.protocol(), ureq::ProxyProtocol::Http | ureq::ProxyProtocol::Https)
        {
            return Err(ureq::Error::Other(Box::new(io::Error::new(
                io::ErrorKind::Unsupported,
                "TERRIO_HTTP_CAINFO/TERRIO_HTTP_UNSAFESSL: SOCKS proxies are not supported with a custom TLS configuration",
            ))));
        }
        Ok(chained)
    }
}

/// TLS with a custom `ClientConfig`: additional roots ([`with_bundle`]) or no verification
/// ([`without_verification`]).
#[derive(Debug)]
struct CustomTlsConnector(Option<Arc<ClientConfig>>);

impl<In: Transport> Connector<In> for CustomTlsConnector {
    type Out = Box<dyn Transport>;

    fn connect(&self, details: &ConnectionDetails, chained: Option<In>) -> Result<Option<Self::Out>, ureq::Error> {
        let Some(transport) = chained else { return Ok(None) };
        if !details.needs_tls() || transport.is_tls() {
            return Ok(Some(transport.boxed()));
        }
        let config =
            self.0.as_ref().ok_or_else(|| ureq::Error::Other(Box::new(io::Error::other("custom TLS configuration is unavailable"))))?;
        // A missing or malformed host is a URL problem, not a TLS one: it stays an HTTP-class error.
        let host = details
            .uri
            .host()
            .ok_or_else(|| ureq::Error::Other(Box::new(io::Error::new(io::ErrorKind::InvalidInput, "missing TLS hostname"))))?;
        let host = host.strip_prefix('[').and_then(|host| host.strip_suffix(']')).unwrap_or(host);
        let name = ServerName::try_from(host.to_owned())
            .map_err(|_| ureq::Error::Other(Box::new(io::Error::new(io::ErrorKind::InvalidInput, "invalid TLS hostname"))))?;
        let mut connection = ClientConnection::new(config.clone(), name)?;
        let mut socket = TransportAdapter::new(transport.boxed(), details.current_time.clone());
        // TransportAdapter's public setter starts its clock now. Subtract time
        // already spent resolving/connecting so the handshake cannot restart the budget.
        let mut timeout = details.timeout;
        if let (Duration::Exact(budget), Instant::Exact(start), Instant::Exact(now)) =
            (timeout.after, details.now, (details.current_time)())
        {
            timeout.after = Duration::Exact(budget.saturating_sub(now.saturating_duration_since(start)));
        }
        socket.set_timeout(timeout);
        connection.complete_io(&mut socket)?;
        Ok(Some(Box::new(CustomTlsTransport {
            buffers: LazyBuffers::new(details.config.input_buffer_size(), details.config.output_buffer_size()),
            stream: StreamOwned::new(connection, socket),
        })))
    }
}

struct CustomTlsTransport {
    buffers: LazyBuffers,
    stream: StreamOwned<ClientConnection, TransportAdapter>,
}

impl Transport for CustomTlsTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        self.stream.get_mut().set_timeout(timeout);
        self.stream.write_all(&self.buffers.output()[..amount])?;
        Ok(())
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        self.stream.get_mut().set_timeout(timeout);
        let amount = self.stream.read(self.buffers.input_append_buf())?;
        self.buffers.input_appended(amount);
        Ok(amount > 0)
    }

    fn is_open(&mut self) -> bool {
        self.stream.get_mut().get_mut().is_open()
    }

    fn is_tls(&self) -> bool {
        true
    }
}

impl fmt::Debug for CustomTlsTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CustomTlsTransport").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A CPU without AVX2, ADX and BMI2 (an Ivy Bridge, say) gets the fallback when the build has
    /// one, and otherwise the features it lacks, not graviola, which would panic.
    #[test]
    #[cfg(target_arch = "x86_64")]
    fn a_cpu_without_avx2_adx_and_bmi2_gets_the_fallback_or_the_missing_features() {
        let ivy_bridge = |feature: &str| !matches!(feature, "avx2" | "adx" | "bmi2");
        assert_eq!(graviola_missing(ivy_bridge), ["avx2", "adx", "bmi2"]);
        assert_eq!(select(graviola_missing(ivy_bridge), || "graviola", Some(|| "ring")), Ok("ring"));
        assert_eq!(select(graviola_missing(ivy_bridge), || "graviola", None::<fn() -> &'static str>), Err(vec!["avx2", "adx", "bmi2"]));
        // One missing feature is enough: graviola asserts each.
        let no_adx = |feature: &str| feature != "adx";
        assert_eq!(select(graviola_missing(no_adx), || "graviola", None::<fn() -> &'static str>), Err(vec!["adx"]));
        let message = unsupported_cpu(&graviola_missing(ivy_bridge));
        assert!(message.contains("needs the x86-64 features aes, pclmulqdq, ssse3, avx, avx2, adx, bmi1, bmi2"), "{message}");
        assert!(message.contains("this CPU lacks avx2, adx, bmi2"), "{message}");
        assert!(message.contains("`ring-fallback`"), "{message}");
    }

    /// An AArch64 CPU without the cryptography extensions (a Cortex-A53 without them, say).
    #[test]
    #[cfg(target_arch = "aarch64")]
    fn a_cpu_without_the_cryptography_extensions_gets_the_fallback_or_the_missing_features() {
        let no_crypto = |feature: &str| feature == "neon";
        assert_eq!(graviola_missing(no_crypto), ["aes", "pmull", "sha2"]);
        assert_eq!(select(graviola_missing(no_crypto), || "graviola", Some(|| "ring")), Ok("ring"));
        assert_eq!(select(graviola_missing(no_crypto), || "graviola", None::<fn() -> &'static str>), Err(vec!["aes", "pmull", "sha2"]));
        assert!(unsupported_cpu(&["aes"]).contains("needs the AArch64 features neon, aes, pmull, sha2"));
    }

    /// A CPU with every feature keeps graviola, whether the build has a fallback or not.
    #[test]
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn a_cpu_with_every_feature_keeps_graviola() {
        assert!(graviola_missing(|_| true).is_empty());
        assert_eq!(select(graviola_missing(|_| true), || "graviola", Some(|| "ring")), Ok("graviola"));
        assert_eq!(select(graviola_missing(|_| true), || "graviola", None::<fn() -> &'static str>), Ok("graviola"));
    }

    /// The provider this process gets agrees with its CPU: graviola's, which then completes a
    /// handshake's first cryptography (random bytes and a key share) without panicking, or ring's
    /// with `ring-fallback`, or the error naming what is missing.
    #[test]
    fn the_process_provider_follows_the_cpu() {
        match crypto_provider() {
            Ok(provider) => {
                let mut random = [0u8; 32];
                provider.secure_random.fill(&mut random).unwrap();
                let group = provider.kx_groups[0];
                group.start().unwrap();
                #[cfg(all(any(target_arch = "x86_64", target_arch = "aarch64"), not(feature = "ring-fallback")))]
                assert!(graviola_missing(cpu_has).is_empty());
            }
            #[cfg(all(any(target_arch = "x86_64", target_arch = "aarch64"), not(feature = "ring-fallback")))]
            Err(reason) => assert!(!graviola_missing(cpu_has).is_empty(), "{reason}"),
            #[cfg(any(feature = "ring-fallback", not(any(target_arch = "x86_64", target_arch = "aarch64"))))]
            Err(reason) => panic!("ring is available to this build: {reason}"),
        }
    }

    #[test]
    fn relative_ca_paths_are_refused_before_reading_a_file() {
        assert_eq!(read_bundle(Path::new("ca.pem")).unwrap_err(), "TERRIO_HTTP_CAINFO: PEM CA bundle path must be absolute");
    }

    #[test]
    fn extra_roots_preserve_mozilla_constraints_even_for_duplicate_public_der() {
        let defaults = webpki_roots::TLS_SERVER_ROOTS;
        let constrained =
            defaults.iter().find(|anchor| anchor.name_constraints.is_some()).expect("snapshot includes a constrained public root");
        let certificate = webpki_root_certs::TLS_SERVER_ROOT_CERTS
            .iter()
            .find(|certificate| {
                let mut store = RootCertStore::empty();
                store.add((*certificate).clone()).unwrap();
                let anchor = &store.roots[0];
                anchor.subject == constrained.subject && anchor.subject_public_key_info == constrained.subject_public_key_info
            })
            .expect("DER snapshot includes the constrained root");
        let mut unconstrained = RootCertStore::empty();
        unconstrained.add(certificate.clone()).unwrap();
        assert_ne!(unconstrained.roots[0].name_constraints, constrained.name_constraints);
        let augmented = augmented_roots([certificate.clone()]).unwrap();
        assert_eq!(augmented.roots.as_slice(), defaults);
    }

    /// A certificate signed with SHA-1 (`sha1WithRSAEncryption`, as webpki 0.103 reports the
    /// leaf of OpenSSL's `x509 -sha1`) or MD5 gets a hint naming the digest and the unverified
    /// escape hatch; another unsupported algorithm gets none. An RSA key shorter than 2048 bits
    /// (`BadSignature`, even with `TERRIO_HTTP_UNSAFESSL`) gets the key-size hint.
    #[test]
    fn weak_certificate_signatures_and_small_keys_name_the_cause() {
        use rustls::CertificateError;
        let unsupported = |id: &[u8]| {
            rustls::Error::InvalidCertificate(CertificateError::UnsupportedSignatureAlgorithmContext {
                signature_algorithm_id: id.to_vec(),
                supported_algorithms: Vec::new(),
            })
        };
        let sha1_rsa = [6, 9, 42, 134, 72, 134, 247, 13, 1, 1, 5, 5, 0];
        let hint = legacy_hint(&unsupported(&sha1_rsa)).unwrap();
        assert!(hint.contains("signed with SHA-1") && hint.contains("TERRIO_HTTP_UNSAFESSL=YES"), "{hint}");
        let md5_rsa = [6, 9, 42, 134, 72, 134, 247, 13, 1, 1, 4, 5, 0];
        assert!(legacy_hint(&unsupported(&md5_rsa)).unwrap().contains("signed with MD5"));
        let sha1_ecdsa = [6, 7, 42, 134, 72, 206, 61, 4, 1];
        assert!(legacy_hint(&unsupported(&sha1_ecdsa)).unwrap().contains("signed with SHA-1"));
        // RSASSA-PSS (1.2.840.113549.1.1.10) is not a weak digest.
        assert_eq!(legacy_hint(&unsupported(&[6, 9, 42, 134, 72, 134, 247, 13, 1, 1, 10])), None);
        let hint = legacy_hint(&rustls::Error::InvalidCertificate(CertificateError::BadSignature)).unwrap();
        assert!(hint.contains("shorter than 2048 bits") && hint.contains("SECLEVEL=1"), "{hint}");
        assert_eq!(legacy_hint(&rustls::Error::InvalidCertificate(CertificateError::UnknownIssuer)), None);
        assert_eq!(legacy_hint(&rustls::Error::InvalidCertificate(CertificateError::Expired)), None);
    }

    /// A client-side refusal of the server's TLS version or of every cipher suite (rustls'
    /// `PeerIncompatible`) gets the same hints as the server's alerts.
    #[test]
    fn incompatible_servers_name_the_cause() {
        use rustls::PeerIncompatible;
        let hint = legacy_hint(&PeerIncompatible::ServerDoesNotSupportTls12Or13.into()).unwrap();
        assert!(hint.contains("only TLS 1.0 or 1.1"), "{hint}");
        let hint = legacy_hint(&PeerIncompatible::NoCipherSuitesInCommon.into()).unwrap();
        assert!(hint.contains("shares no cipher suite"), "{hint}");
        assert_eq!(legacy_hint(&rustls::Error::AlertReceived(rustls::AlertDescription::BadCertificate)), None);
    }
}
