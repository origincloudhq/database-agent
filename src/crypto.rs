//! The cryptography of everything the agent does with TLS.

use crate::error::{Error, Result};
use rustls::crypto::CryptoProvider;

/// The provider of rustls, on a CPU it runs on.
pub fn provider() -> Result<CryptoProvider> {
    supported()?;
    Ok(rustls_graviola::default_provider())
}

/// graviola panics on a CPU without what it needs: asked first.
pub fn supported() -> Result<()> {
    #[cfg(target_arch = "x86_64")]
    if !(std::arch::is_x86_feature_detected!("aes")
        && std::arch::is_x86_feature_detected!("pclmulqdq")
        && std::arch::is_x86_feature_detected!("ssse3")
        && std::arch::is_x86_feature_detected!("avx")
        && std::arch::is_x86_feature_detected!("avx2")
        && std::arch::is_x86_feature_detected!("adx")
        && std::arch::is_x86_feature_detected!("bmi2"))
    {
        return Err(Error::Config(
            "this CPU lacks what the agent's TLS needs (AES, AVX2, ADX, BMI2)".into(),
        ));
    }
    Ok(())
}
