//! The SDK version.

/// The SDK version, also sent in the `User-Agent` header as `tradesmart-rust/<VERSION>`.
pub const VERSION: &str = "2.3.0";

#[cfg(test)]
mod tests {
    use super::VERSION;

    #[test]
    fn version_is_2_3_0_and_matches_the_package() {
        assert_eq!(VERSION, "2.3.0");
        assert_eq!(VERSION, env!("CARGO_PKG_VERSION"));
    }
}
