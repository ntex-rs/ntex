//! Certificates presented by a TLS peer.
use ntex_bytes::Bytes;

use crate::x509::{Certificate, Error};

/// Leaf certificate and additional chain certificates presented by a TLS peer.
///
/// Built from `PeerCertDer` and `PeerCertChainDer`, which are moved out of the io query with
/// `QueryItem::into_inner`. A chain being present does **not** imply trust. Use
/// [`crate::x509::trust::CaCerts::is_trusted`] to verify trust.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerCerts {
    leaf: Certificate,
    chain: Vec<Certificate>,
}

impl PeerCerts {
    /// Parses the peer leaf certificate and chain, taking ownership of the buffers.
    ///
    /// `chain` is expected leaf first, in the order sent by the peer. If its first element is
    /// the leaf itself, as on the ntex-tls OpenSSL server side, it is removed. [`Self::chain`]
    /// therefore never contains the leaf. Trailing data after either copy of the leaf is
    /// ignored, as in [`Certificate::from_der`].
    ///
    /// # Errors
    /// Returns [`Error::InvalidDer`] if the leaf or any chain certificate cannot be parsed.
    pub fn from_der(leaf: Bytes, chain: Vec<Bytes>) -> Result<Self, Error> {
        let leaf = Certificate::from_der(leaf)?;
        let mut chain = chain.into_iter().peekable();
        if chain
            .peek()
            .is_some_and(|first| first.starts_with(leaf.der()))
        {
            chain.next();
        }
        let chain = chain
            .map(Certificate::from_der)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(PeerCerts { leaf, chain })
    }

    /// Creates peer certificates from already parsed certificates.
    ///
    /// `chain` must not contain the leaf and must list the leaf's issuer first.
    #[must_use]
    pub fn new(leaf: Certificate, chain: Vec<Certificate>) -> Self {
        PeerCerts { leaf, chain }
    }

    /// Peer (leaf) certificate.
    #[must_use]
    pub fn leaf(&self) -> &Certificate {
        &self.leaf
    }

    /// Additional certificates sent by the peer, without the leaf and with the leaf's issuer
    /// first.
    #[must_use]
    pub fn chain(&self) -> &[Certificate] {
        &self.chain
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::x509::testgen::{self, San};

    /// STATEMENT: Peer parsing removes the redundant leaf but retains issuer certificates.
    ///
    /// HOW:
    /// - Parse chains with and without a repeated leaf, an empty chain, and malformed DER.
    #[test]
    fn strips_leaf_from_chain() {
        let k = testgen::key();
        let san = San::default();
        let ca = testgen::cert("ca", true, None, &k, &san, (-1, 1));
        let k2 = testgen::key();
        let leaf = testgen::cert("leaf", false, Some((&ca, &k)), &k2, &san, (-1, 1));
        let leaf_der = leaf.der().clone();
        let ca_der = ca.der().clone();

        let p =
            PeerCerts::from_der(leaf_der.clone(), vec![leaf_der.clone(), ca_der.clone()]).unwrap();
        assert_eq!(p.leaf().subject_cn(), Some("leaf"));
        assert_eq!(p.chain().len(), 1);
        assert_eq!(p.chain()[0].subject_cn(), Some("ca"));

        let p = PeerCerts::from_der(leaf_der.clone(), vec![ca_der]).unwrap();
        assert_eq!(p.chain().len(), 1);
        let p = PeerCerts::from_der(leaf_der.clone(), vec![]).unwrap();
        assert_eq!(p.chain(), []);
        assert!(PeerCerts::from_der(leaf_der, vec![Bytes::from_static(b"x")]).is_err());
    }

    /// STATEMENT: The repeated leaf is removed when either copy carries trailing data.
    ///
    /// HOW:
    /// - Parse a leaf with trailing bytes and a chain starting with the plain leaf, then the
    ///   reverse.
    /// - Check the chain holds only the CA and the leaf DER has no trailing bytes.
    #[test]
    fn strips_leaf_with_trailing_data() {
        let k = testgen::key();
        let san = San::default();
        let ca = testgen::cert("ca", true, None, &k, &san, (-1, 1));
        let leaf = testgen::cert(
            "leaf",
            false,
            Some((&ca, &k)),
            &testgen::key(),
            &san,
            (-1, 1),
        );
        let padded = Bytes::from([leaf.der().as_ref(), b"\0\0"].concat());

        for (leaf_der, first) in [
            (padded.clone(), leaf.der().clone()),
            (leaf.der().clone(), padded),
        ] {
            let p = PeerCerts::from_der(leaf_der, vec![first, ca.der().clone()]).unwrap();
            assert_eq!(p.leaf().der(), leaf.der());
            assert_eq!(p.chain(), std::slice::from_ref(&ca));
        }
    }
}
