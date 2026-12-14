use std::fmt;

/// Error returned by x509 operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Input is not valid DER encoded X.509 data.
    InvalidDer(String),
    /// Input is not valid PEM.
    InvalidPem(String),
    /// PKCS#12 or key material could not be loaded.
    InvalidIdentity(String),
    /// The requested item (a certificate in a store) was not found.
    NotFound(String),
    /// The crypto backend failed.
    Backend(String),
    /// The operation is not supported on this platform or for this key type.
    Unsupported(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::InvalidDer(e) => write!(f, "Invalid DER certificate: {e}"),
            Error::InvalidPem(e) => write!(f, "Invalid PEM certificate: {e}"),
            Error::InvalidIdentity(e) => write!(f, "Invalid identity: {e}"),
            Error::NotFound(e) => write!(f, "Not found: {e}"),
            Error::Backend(e) => write!(f, "Crypto backend error: {e}"),
            Error::Unsupported(e) => write!(f, "Unsupported: {e}"),
        }
    }
}

impl std::error::Error for Error {}

#[cfg(test)]
mod tests {
    use super::*;

    /// STATEMENT: Each error kind displays its own prefix followed by the detail message.
    ///
    /// HOW:
    /// - Format every variant with the same detail and compare the full message.
    #[test]
    fn display() {
        for (error, expected) in [
            (Error::InvalidDer("x".into()), "Invalid DER certificate: x"),
            (Error::InvalidPem("x".into()), "Invalid PEM certificate: x"),
            (Error::InvalidIdentity("x".into()), "Invalid identity: x"),
            (Error::NotFound("x".into()), "Not found: x"),
            (Error::Backend("x".into()), "Crypto backend error: x"),
            (Error::Unsupported("x".into()), "Unsupported: x"),
        ] {
            assert_eq!(error.to_string(), expected);
        }
    }
}
