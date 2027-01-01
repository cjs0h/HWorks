// What HWorks speaks TLS 1.3 with, as a server and to a `Remote`: the algorithms of CNSA 2.0
// (draft-becker-cnsa2-tls-profile). Hardly any client has its key exchange yet, so the others get a
// hybrid, which holds for as long as its ML-KEM does. None is left to a key exchange without one:
// who records it today may read it later.

use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::{CipherSuite, NamedGroup, SignatureScheme, SupportedProtocolVersion};

pub(crate) const CNSA: NamedGroup = NamedGroup::MLKEM1024;
pub(crate) const KEY_EXCHANGES: [NamedGroup; 3] = [
    CNSA,
    NamedGroup::secp384r1MLKEM1024,
    NamedGroup::X25519MLKEM768,
];

pub(crate) static VERSIONS: &[&SupportedProtocolVersion] = &[&rustls::version::TLS13];

// The one the application installed, or that of rustls, with each key exchange rustls has: by
// default it leaves out the one of CNSA 2.0.
#[cfg(any(feature = "tls-aws-lc-rs", feature = "remote"))]
pub(crate) fn aws_lc_rs() -> CryptoProvider {
    use rustls::crypto::aws_lc_rs::{ALL_KX_GROUPS, default_provider};

    let installed = CryptoProvider::get_default();
    CryptoProvider {
        kx_groups: ALL_KX_GROUPS.to_vec(),
        ..installed.map_or_else(default_provider, |installed| (**installed).clone())
    }
}

// `provider` with no more than `key_exchanges`, the one to have soonest first. `None` if it has
// none of them, or not the cipher.
pub(crate) fn only(
    provider: &CryptoProvider,
    key_exchanges: &[NamedGroup],
) -> Option<CryptoProvider> {
    let mut provider = provider.clone();
    let of_provider = std::mem::take(&mut provider.kx_groups);
    provider.kx_groups = key_exchanges
        .iter()
        .filter_map(|name| of_provider.iter().find(|group| group.name() == *name))
        .copied()
        .collect();
    provider
        .cipher_suites
        .retain(|cipher| cipher.suite() == CipherSuite::TLS13_AES_256_GCM_SHA384);
    let whole = !provider.kx_groups.is_empty() && !provider.cipher_suites.is_empty();
    whole.then_some(provider)
}

// `provider` with the algorithms of CNSA 2.0 alone, for certificates and signatures too. `None` if
// it lacks one.
pub(crate) fn cnsa_only(provider: &CryptoProvider) -> Option<CryptoProvider> {
    let mut provider = only(provider, &[CNSA])?;
    let all = provider.signature_verification_algorithms.mapping;
    let of_cnsa = |(scheme, _): &(SignatureScheme, _)| *scheme == SignatureScheme::ML_DSA_87;
    let at = all.iter().position(of_cnsa)?;
    provider.signature_verification_algorithms = WebPkiSupportedAlgorithms {
        all: all[at].1,
        mapping: &all[at..=at],
    };
    Some(provider)
}

#[cfg(all(test, feature = "tls-aws-lc-rs", feature = "tls-ring"))]
mod tests {
    use rustls::crypto::{aws_lc_rs, ring};

    use super::*;

    #[test]
    fn a_provider_without_a_post_quantum_key_exchange_or_the_cipher_is_of_no_use() {
        // Deprecated for just that.
        #[allow(deprecated)]
        let ring = ring::default_provider();
        assert!(only(&ring, &KEY_EXCHANGES).is_none());

        let mut aws = super::aws_lc_rs();
        assert!(only(&aws, &KEY_EXCHANGES).is_some());
        assert!(cnsa_only(&aws).is_some());
        // As when an application installs ring, which a `Remote` then completes.
        let completed = CryptoProvider {
            kx_groups: aws.kx_groups.clone(),
            ..ring
        };
        assert!(only(&completed, &KEY_EXCHANGES).is_some());
        assert!(cnsa_only(&completed).is_none());
        aws.cipher_suites = vec![aws_lc_rs::cipher_suite::TLS13_AES_128_GCM_SHA256];
        assert!(only(&aws, &KEY_EXCHANGES).is_none());
    }

    #[test]
    fn what_is_left_is_in_the_order_asked_for() {
        let left = only(&super::aws_lc_rs(), &KEY_EXCHANGES).unwrap();
        let names: Vec<_> = left.kx_groups.iter().map(|group| group.name()).collect();
        assert_eq!(names, KEY_EXCHANGES);
        assert_eq!(left.cipher_suites.len(), 1);
    }
}
